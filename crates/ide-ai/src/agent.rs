//! A bounded agent run: a finite state machine that the host drives.
//!
//! ```text
//! objective -> Planning -> PlanReady --approve--> Working
//! Working -> (model asks for tools) -> RunningTool | NeedsApproval | ReviewingProposal
//!         -> results -> Working -> ... -> Finished
//! any state --stop / revoke / limit / failure--> Stopped | Failed
//! ```
//!
//! Rules:
//! - Nothing runs in the background: the run advances only when the host
//!   calls [`AgentRun::tick`] and delivers events with
//!   [`AgentRun::on_event`]. One model request and one tool call at a time.
//! - The planning request carries the objective and the tool list only.
//!   Workspace content is sent only after the user approved the plan,
//!   under an [`Operation::AgentRun`] grant bound to this run, its
//!   workspace, permission epoch, provider and model. Stopping revokes it.
//! - The model never authorizes anything. Read tools run inside the
//!   approved scope; debugger snapshots need the user's separate debugger
//!   grant; proposals wait for the user's review in the host; a configured
//!   task runs only after the user approves its exact execution plan.
//! - Hard limits (iterations, tool calls, tokens, context size, tool
//!   output, wall clock, files, cost) stop the run. Nothing the model says
//!   changes them. When cost cannot be calculated the user must agree to
//!   an unknown cost before the run starts, and tokens are still bounded
//!   (estimated when the provider does not report them).
//! - Tool output is framed as untrusted data ([`frame_output`]).
//! - After a stop, late model events and tool results are discarded.

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::context::{UNTRUSTED_NOTE, estimate_tokens};
use crate::host::ContextRequest;
use crate::model::{Count, Exchange, ModelRequest, Pricing, ToolCall, ToolResult, Usage};
use crate::permission::{GrantId, Operation, PathScope, WorkspaceScope};
use crate::registry::{Purpose, ResolvedRoute};
use crate::service::{AiJobId, AiService};
use crate::tools::{
    ExecutionPlan, ToolAccess, ToolDef, ToolError, ToolErrorKind, ToolHost, ToolInput, ToolOutput,
    ToolRegistry, ToolStart, frame_output,
};
use crate::{AiError, AiEvent};

/// Instructions for the planning request.
pub const PLAN_SYSTEM: &str = "You are a coding agent inside a code editor. Before doing \
anything, write a short numbered plan for the objective: what you will read, what you expect \
to change and which configured build or test task you will ask to run. You cannot read or \
change anything yet; the user approves the plan first. Answer with the plan only.";

/// Instructions for the working requests.
pub const AGENT_SYSTEM: &str = "You are a coding agent inside a code editor, carrying out the \
approved plan with the tools offered. Read before proposing. Change code only with \
axiom.propose_edit; the user reviews every proposal and may reject it. Run builds and tests \
only with axiom.run_task, by task id; the user approves each run. Report actual results from \
tools, never guesses, and say plainly what is unresolved. When you are done, answer without \
calling tools: summarise what changed, what the build and tests reported and what remains.";

/// Hard bounds on one run. Only the user sets them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentLimits {
    /// Model requests after the plan.
    pub max_iterations: u32,
    pub max_tool_calls: u32,
    /// Input plus output tokens over the whole run (actual where
    /// reported, otherwise estimated).
    pub max_tokens: u64,
    /// Largest request body.
    pub max_context_bytes: usize,
    /// Largest tool result returned to the model.
    pub max_tool_output_bytes: usize,
    pub max_wall: Duration,
    /// Distinct workspace files read or proposed.
    pub max_files: usize,
    /// Cost cap in millionths of the pricing currency, when calculable.
    pub max_cost_micros: Option<u64>,
}

impl Default for AgentLimits {
    fn default() -> Self {
        Self {
            max_iterations: 8,
            max_tool_calls: 24,
            max_tokens: 200_000,
            max_context_bytes: 256 * 1024,
            max_tool_output_bytes: 32 * 1024,
            max_wall: Duration::from_secs(600),
            max_files: 40,
            max_cost_micros: Some(1_000_000),
        }
    }
}

/// Where a run is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentState {
    /// Waiting for the model's plan.
    Planning,
    /// The plan is shown; the user approves it or stops.
    PlanReady {
        plan: String,
    },
    /// A model request is running, or the next one is about to be sent.
    Working,
    /// A tool call is running in the host.
    RunningTool {
        call: u64,
        tool: String,
    },
    /// A configured task waits for the user's approval.
    NeedsApproval {
        call: u64,
        plan: ExecutionPlan,
    },
    /// A proposal waits for the user's review in the host.
    ReviewingProposal {
        call: u64,
    },
    Finished {
        summary: String,
    },
    Stopped {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

impl AgentState {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            AgentState::Finished { .. } | AgentState::Stopped { .. } | AgentState::Failed { .. }
        )
    }

    pub fn label(&self) -> String {
        match self {
            AgentState::Planning => "planning".into(),
            AgentState::PlanReady { .. } => "waiting for plan approval".into(),
            AgentState::Working => "working".into(),
            AgentState::RunningTool { tool, .. } => format!("running {tool}"),
            AgentState::NeedsApproval { plan, .. } => {
                format!("waiting for approval to run {}", plan.label)
            }
            AgentState::ReviewingProposal { .. } => "waiting for proposal review".into(),
            AgentState::Finished { .. } => "finished".into(),
            AgentState::Stopped { reason } => format!("stopped: {reason}"),
            AgentState::Failed { reason } => format!("failed: {reason}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    /// The model's text.
    Model,
    /// A tool call and its outcome.
    Tool,
    /// A user decision.
    Decision,
    /// A limit, permission or state change.
    Note,
}

/// One line of the run's activity, shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    /// Time since the run started.
    pub at: Duration,
    pub kind: ActivityKind,
    pub text: String,
}

/// Audit of one tool call: no file contents, arguments beyond paths and
/// ids, or secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolAudit {
    /// Qualified id, `axiom.read_range@1`.
    pub tool: String,
    /// Paths or ids the call named.
    pub action: String,
    /// Allowed, refused (and why), approved or declined by the user.
    pub decision: String,
    pub outcome: String,
    pub duration: Duration,
}

/// Token and cost totals for the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AgentUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Some counts are local estimates.
    pub estimated: bool,
    /// Millionths of the pricing currency; `None` when not calculable.
    pub cost_micros: Option<u64>,
}

impl AgentUsage {
    pub fn tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }

    pub fn summary(&self, pricing: Option<&Pricing>) -> String {
        let mark = if self.estimated {
            " (some estimated)"
        } else {
            ""
        };
        let mut text = format!(
            "tokens in {}, out {}{mark}",
            self.input_tokens, self.output_tokens
        );
        match (self.cost_micros, pricing) {
            (Some(micros), Some(p)) => {
                text.push_str(&format!(
                    ", cost {}.{:06} {}",
                    micros / 1_000_000,
                    micros % 1_000_000,
                    p.currency
                ));
            }
            _ => text.push_str(", cost unknown"),
        }
        text
    }
}

struct Turn {
    job: AiJobId,
    text: String,
    calls: Vec<ToolCall>,
    usage: Option<Usage>,
    estimated_input: u64,
    done: Option<Result<(), String>>,
}

struct InFlight {
    id: u64,
    call_id: String,
    def: ToolDef,
    input: ToolInput,
    started: Instant,
    deadline: Option<Instant>,
    decision: String,
}

/// One agent run.
pub struct AgentRun {
    objective: String,
    limits: AgentLimits,
    state: AgentState,
    tools: ToolRegistry,
    route: ResolvedRoute,
    scope: WorkspaceScope,
    cost_known: bool,
    plan: Option<String>,
    exchanges: Vec<Exchange>,
    turn: Option<Turn>,
    queue: VecDeque<ToolCall>,
    results: Vec<ToolResult>,
    in_flight: Option<InFlight>,
    activity: Vec<Activity>,
    audit: Vec<ToolAudit>,
    usage: AgentUsage,
    started: Instant,
    iterations: u32,
    tool_calls: u32,
    files: BTreeSet<String>,
    grant: Option<GrantId>,
    next_call: u64,
    debugger_revision: Option<u64>,
}

impl std::fmt::Debug for AgentRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRun")
            .field("state", &self.state)
            .field("iterations", &self.iterations)
            .field("tool_calls", &self.tool_calls)
            .finish()
    }
}

/// Most characters in an objective.
pub const MAX_OBJECTIVE_CHARS: usize = 4000;

impl AgentRun {
    /// Whether the agent route's cost can be calculated (prices configured
    /// and usage reported by the provider).
    pub fn cost_known(service: &AiService) -> Result<bool, AiError> {
        let route = service.registry().route(Purpose::Agent)?;
        Ok(route.pricing.is_some() && route.capabilities.usage)
    }

    /// Start a run: send the planning request (objective and tool list,
    /// no workspace content). `accept_unknown_cost` is the user's consent
    /// to a run whose cost cannot be calculated.
    pub fn start(
        service: &mut AiService,
        host: &dyn crate::host::AiHost,
        objective: &str,
        limits: AgentLimits,
        accept_unknown_cost: bool,
        now: Instant,
    ) -> Result<Self, AiError> {
        let objective = objective.trim();
        if objective.is_empty() {
            return Err(AiError::NotConfigured(
                "describe the objective first".into(),
            ));
        }
        if objective.chars().count() > MAX_OBJECTIVE_CHARS {
            return Err(AiError::NotConfigured(format!(
                "the objective is longer than {MAX_OBJECTIVE_CHARS} characters"
            )));
        }
        let route = service.registry().route(Purpose::Agent)?;
        if !route.capabilities.tools {
            return Err(AiError::NotConfigured(format!(
                "{} is not marked as supporting tool calls; the agent needs a model that does",
                route.route
            )));
        }
        let cost_known = route.pricing.is_some() && route.capabilities.usage;
        if !cost_known && !accept_unknown_cost {
            return Err(AiError::Denied(
                "the cost of this run cannot be calculated (no prices configured, or the \
                 provider does not report usage); agree to an unknown cost to start"
                    .into(),
            ));
        }
        let scope = host
            .ai_scope()
            .ok_or_else(|| AiError::Denied("no workspace is open".into()))?;
        let tools = ToolRegistry::builtin();
        let mut listing = String::new();
        for def in tools.tools() {
            listing.push_str(&format!(
                "- {} ({}): {}\n",
                def.qualified(),
                def.access.label(),
                def.description
            ));
        }
        let request = ModelRequest {
            system: Some(PLAN_SYSTEM.to_owned()),
            messages: vec![crate::ChatMessage {
                role: "user",
                content: format!(
                    "Objective:\n{objective}\n\nTools available after the plan is approved:\n{listing}"
                ),
            }],
            tools: Vec::new(),
            max_output_tokens: Some(
                route
                    .capabilities
                    .output_tokens
                    .map_or(2048, |t| t.min(2048)),
            ),
            exchanges: Vec::new(),
        };
        let prepared = service.prepare_request(
            host,
            Purpose::Agent,
            "Agent plan",
            request,
            Operation::ShareSelection,
            Vec::new(),
        )?;
        let estimated_input = estimate_tokens(&prepared.body);
        let job = service.send(host, prepared, now)?;
        let mut run = Self {
            objective: objective.to_owned(),
            limits,
            state: AgentState::Planning,
            tools,
            route,
            scope,
            cost_known,
            plan: None,
            exchanges: Vec::new(),
            turn: Some(Turn {
                job,
                text: String::new(),
                calls: Vec::new(),
                usage: None,
                estimated_input,
                done: None,
            }),
            queue: VecDeque::new(),
            results: Vec::new(),
            in_flight: None,
            activity: Vec::new(),
            audit: Vec::new(),
            usage: AgentUsage {
                cost_micros: cost_known.then_some(0),
                ..AgentUsage::default()
            },
            started: now,
            iterations: 0,
            tool_calls: 0,
            files: BTreeSet::new(),
            grant: None,
            next_call: 0,
            debugger_revision: None,
        };
        run.note(
            now,
            ActivityKind::Note,
            format!("Asked {} for a plan", run.route.route),
        );
        Ok(run)
    }

    // ---- accessors ----------------------------------------------------------

    pub fn objective(&self) -> &str {
        &self.objective
    }

    pub fn state(&self) -> &AgentState {
        &self.state
    }

    pub fn plan(&self) -> Option<&str> {
        self.plan.as_deref()
    }

    pub fn limits(&self) -> &AgentLimits {
        &self.limits
    }

    pub fn activity(&self) -> &[Activity] {
        &self.activity
    }

    pub fn audit(&self) -> &[ToolAudit] {
        &self.audit
    }

    pub fn usage(&self) -> &AgentUsage {
        &self.usage
    }

    pub fn pricing(&self) -> Option<&Pricing> {
        self.route.pricing.as_ref()
    }

    pub fn destination(&self) -> String {
        format!(
            "{} at {}, model {}",
            self.route.kind.label(),
            self.route.endpoint,
            self.route.route.model
        )
    }

    pub fn iterations(&self) -> u32 {
        self.iterations
    }

    pub fn tool_calls(&self) -> u32 {
        self.tool_calls
    }

    /// Workspace files read or proposed so far.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(String::as_str)
    }

    /// The model request in flight, if any.
    pub fn job(&self) -> Option<AiJobId> {
        self.turn.as_ref().map(|t| t.job)
    }

    /// The run is waiting for the user (plan, task approval or review).
    pub fn waiting_for_user(&self) -> bool {
        matches!(
            self.state,
            AgentState::PlanReady { .. }
                | AgentState::NeedsApproval { .. }
                | AgentState::ReviewingProposal { .. }
        )
    }

    fn note(&mut self, now: Instant, kind: ActivityKind, text: String) {
        self.activity.push(Activity {
            at: now.saturating_duration_since(self.started),
            kind,
            text,
        });
    }

    // ---- events ----------------------------------------------------------------

    /// Deliver an event from the service. Events of other jobs, and of
    /// a run that ended, are ignored.
    pub fn on_event(&mut self, job: AiJobId, event: &AiEvent) {
        if self.state.is_terminal() {
            return;
        }
        let Some(turn) = self.turn.as_mut().filter(|t| t.job == job) else {
            return;
        };
        if turn.done.is_some() {
            return;
        }
        match event {
            AiEvent::Chunk(text) => turn.text.push_str(text),
            AiEvent::ToolCall(call) => turn.calls.push(call.clone()),
            AiEvent::Usage(usage) => turn.usage = Some(*usage),
            AiEvent::Stopped(_) => {}
            AiEvent::Finished => turn.done = Some(Ok(())),
            AiEvent::Failed(message) => turn.done = Some(Err(message.clone())),
            AiEvent::Cancelled => turn.done = Some(Err("the request was cancelled".into())),
        }
    }

    // ---- user decisions -----------------------------------------------------------

    /// The user approved the plan: grant this run, then send the first
    /// working request.
    pub fn approve_plan(
        &mut self,
        service: &mut AiService,
        host: &mut dyn ToolHost,
        now: Instant,
    ) -> Result<(), AiError> {
        if !matches!(self.state, AgentState::PlanReady { .. }) {
            return Err(AiError::Stale(
                "there is no plan waiting for approval".into(),
            ));
        }
        let route = service.registry().route(Purpose::Agent)?;
        if route.generation != self.route.generation || route.route != self.route.route {
            self.halt(
                service,
                host,
                AgentState::Stopped {
                    reason: "the AI provider or model changed".into(),
                },
                now,
            );
            return Err(AiError::Stale("the AI provider or model changed".into()));
        }
        if host.ai_scope().as_ref() != Some(&self.scope) {
            self.halt(
                service,
                host,
                AgentState::Stopped {
                    reason: "the workspace or its permissions changed".into(),
                },
                now,
            );
            return Err(AiError::Stale(
                "the workspace or its permissions changed".into(),
            ));
        }
        let remaining = self
            .limits
            .max_wall
            .saturating_sub(now.saturating_duration_since(self.started));
        let grant = service
            .grant(
                self.scope.clone(),
                &route,
                Operation::AgentRun,
                PathScope::Under(self.scope.root.clone()),
                now + remaining,
            )
            .map_err(|e| AiError::Denied(e.to_string()))?;
        self.grant = Some(grant);
        self.note(now, ActivityKind::Decision, "You approved the plan".into());
        self.state = AgentState::Working;
        self.send_turn(service, host, now);
        Ok(())
    }

    /// The user approved running the configured task the run asked for.
    pub fn approve_execution(
        &mut self,
        service: &mut AiService,
        host: &mut dyn ToolHost,
        now: Instant,
    ) -> Result<(), AiError> {
        let AgentState::NeedsApproval { call, plan } = self.state.clone() else {
            return Err(AiError::Stale("no task is waiting for approval".into()));
        };
        if plan.epoch != self.scope.epoch {
            self.halt(
                service,
                host,
                AgentState::Stopped {
                    reason: "workspace trust changed".into(),
                },
                now,
            );
            return Err(AiError::Stale("workspace trust changed".into()));
        }
        let Some(flight) = self.in_flight.as_mut().filter(|f| f.id == call) else {
            return Err(AiError::Stale("the call is gone".into()));
        };
        flight.decision = format!("approved by you: {}", plan.label);
        let (def, input) = (flight.def.clone(), flight.input.clone());
        self.note(
            now,
            ActivityKind::Decision,
            format!("You approved running {}", plan.label),
        );
        match host.start_tool(call, &input, &def.limits, Some(&plan)) {
            Ok(ToolStart::Pending) => {
                if let Some(flight) = self.in_flight.as_mut() {
                    flight.deadline = Some(now + def.limits.timeout);
                }
                self.state = AgentState::RunningTool {
                    call,
                    tool: def.qualified(),
                };
            }
            Ok(ToolStart::Done(output)) => self.complete_call(host, Ok(output), now),
            Err(err) => self.complete_call(host, Err(err), now),
        }
        self.advance(service, host, now);
        Ok(())
    }

    /// The user declined the task run; the model is told.
    pub fn decline_execution(
        &mut self,
        service: &mut AiService,
        host: &mut dyn ToolHost,
        now: Instant,
    ) {
        let AgentState::NeedsApproval { plan, .. } = self.state.clone() else {
            return;
        };
        if let Some(flight) = self.in_flight.as_mut() {
            flight.decision = "declined by you".into();
        }
        self.note(
            now,
            ActivityKind::Decision,
            format!("You declined running {}", plan.label),
        );
        self.complete_call(
            host,
            Err(ToolError::new(
                ToolErrorKind::Denied,
                format!("the user declined to run {}", plan.label),
            )),
            now,
        );
        self.advance(service, host, now);
    }

    /// Stop the run: cancel the model request and any host work, and
    /// revoke the run's grant.
    pub fn stop(
        &mut self,
        service: &mut AiService,
        host: &mut dyn ToolHost,
        reason: &str,
        now: Instant,
    ) {
        if self.state.is_terminal() {
            return;
        }
        self.halt(
            service,
            host,
            AgentState::Stopped {
                reason: reason.to_owned(),
            },
            now,
        );
    }

    fn halt(
        &mut self,
        service: &mut AiService,
        host: &mut dyn ToolHost,
        state: AgentState,
        now: Instant,
    ) {
        if let Some(turn) = self.turn.take() {
            service.abandon(turn.job);
        }
        if let Some(flight) = self.in_flight.take() {
            host.cancel_tool(flight.id);
            self.audit.push(ToolAudit {
                tool: flight.def.qualified(),
                action: flight.input.summary(),
                decision: flight.decision,
                outcome: "cancelled: the run ended".into(),
                duration: now.saturating_duration_since(flight.started),
            });
        }
        self.queue.clear();
        if let Some(grant) = self.grant.take() {
            service.revoke_grant(grant);
        }
        self.note(now, ActivityKind::Note, state.label());
        self.state = state;
    }

    // ---- driving ---------------------------------------------------------------

    /// Advance the run: enforce limits and permissions, collect finished
    /// model turns and tool results, start the next call or request.
    pub fn tick(&mut self, service: &mut AiService, host: &mut dyn ToolHost, now: Instant) {
        if self.state.is_terminal() {
            return;
        }
        if let Some(reason) = self.violation(service, host, now) {
            self.halt(service, host, AgentState::Stopped { reason }, now);
            return;
        }
        if self.turn.as_ref().is_some_and(|t| t.done.is_some()) {
            let turn = self.turn.take().expect("checked");
            self.finish_turn(service, host, turn, now);
            if self.state.is_terminal() {
                return;
            }
        }
        if let Some(flight) = &self.in_flight
            && matches!(
                self.state,
                AgentState::RunningTool { .. } | AgentState::ReviewingProposal { .. }
            )
        {
            let id = flight.id;
            let deadline = flight.deadline;
            let timeout = flight.def.limits.timeout;
            if let Some(result) = host.poll_tool(id) {
                self.complete_call(host, result, now);
            } else if deadline.is_some_and(|d| now >= d) {
                host.cancel_tool(id);
                self.complete_call(
                    host,
                    Err(ToolError::new(
                        ToolErrorKind::Limit,
                        format!(
                            "the tool took longer than {}s and was stopped",
                            timeout.as_secs()
                        ),
                    )),
                    now,
                );
            }
        }
        self.advance(service, host, now);
    }

    /// When the host should tick again for a deadline.
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.state.is_terminal() {
            return None;
        }
        let wall = self.started + self.limits.max_wall;
        Some(match self.in_flight.as_ref().and_then(|f| f.deadline) {
            Some(d) => d.min(wall),
            None => wall,
        })
    }

    /// Start queued calls and send the next request when all results are in.
    fn advance(&mut self, service: &mut AiService, host: &mut dyn ToolHost, now: Instant) {
        if self.state.is_terminal() || self.turn.is_some() {
            return;
        }
        while self.in_flight.is_none() && !self.state.is_terminal() {
            let Some(call) = self.queue.pop_front() else {
                break;
            };
            self.begin_call(service, host, call, now);
        }
        if self.in_flight.is_none()
            && self.queue.is_empty()
            && !self.results.is_empty()
            && !self.state.is_terminal()
        {
            let results = std::mem::take(&mut self.results);
            self.exchanges.push(Exchange::ToolResults(results));
            self.send_turn(service, host, now);
        }
    }

    /// A reason to stop now, if any.
    fn violation(&self, service: &AiService, host: &dyn ToolHost, now: Instant) -> Option<String> {
        if now.saturating_duration_since(self.started) >= self.limits.max_wall {
            return Some(format!(
                "time limit of {}s reached",
                self.limits.max_wall.as_secs()
            ));
        }
        if let Err(err) = host.sharing_allowed() {
            return Some(format!("sharing is no longer allowed: {err}"));
        }
        if host.ai_scope().as_ref() != Some(&self.scope) {
            return Some("the workspace or its permissions changed".into());
        }
        if !service.is_enabled() {
            return Some("AI was turned off".into());
        }
        if let Some(grant) = self.grant
            && !service.grants().is_live(grant, now)
        {
            return Some("the agent's permission was revoked".into());
        }
        if self.usage.tokens() > self.limits.max_tokens {
            return Some(format!("token limit of {} reached", self.limits.max_tokens));
        }
        if let (Some(cost), Some(cap)) = (self.usage.cost_micros, self.limits.max_cost_micros)
            && cost > cap
        {
            return Some("cost limit reached".into());
        }
        None
    }

    fn account(&mut self, turn: &Turn) {
        let output_estimate = estimate_tokens(&turn.text)
            + turn
                .calls
                .iter()
                .map(|c| estimate_tokens(&c.arguments.to_string()))
                .sum::<u64>();
        let usage = turn.usage.unwrap_or_default();
        let input = match usage.input {
            Count::Actual(n) => n,
            _ => {
                self.usage.estimated = true;
                turn.estimated_input
            }
        };
        let output = match usage.output {
            Count::Actual(n) => n,
            _ => {
                self.usage.estimated = true;
                output_estimate
            }
        };
        self.usage.input_tokens += input;
        self.usage.output_tokens += output;
        self.usage.cost_micros = match (
            self.usage.cost_micros,
            usage.cost_micros(self.route.pricing.as_ref()),
        ) {
            (Some(total), Some(cost)) if self.cost_known => Some(total + cost),
            _ => None,
        };
    }

    fn finish_turn(
        &mut self,
        service: &mut AiService,
        host: &mut dyn ToolHost,
        turn: Turn,
        now: Instant,
    ) {
        self.account(&turn);
        let result = turn.done.clone().unwrap_or(Ok(()));
        if let Err(message) = result {
            let state = AgentState::Failed { reason: message };
            self.halt(service, host, state, now);
            return;
        }
        if let Some(reason) = self.violation(service, host, now) {
            self.halt(service, host, AgentState::Stopped { reason }, now);
            return;
        }
        let text = turn.text.trim().to_owned();
        if self.state == AgentState::Planning {
            if !turn.calls.is_empty() {
                self.halt(
                    service,
                    host,
                    AgentState::Failed {
                        reason: "the model called tools before the plan was approved".into(),
                    },
                    now,
                );
                return;
            }
            if text.is_empty() {
                self.halt(
                    service,
                    host,
                    AgentState::Failed {
                        reason: "the model returned no plan".into(),
                    },
                    now,
                );
                return;
            }
            self.plan = Some(text.clone());
            self.note(now, ActivityKind::Model, text.clone());
            self.state = AgentState::PlanReady { plan: text };
            return;
        }
        if !text.is_empty() {
            self.note(now, ActivityKind::Model, text.clone());
        }
        self.exchanges.push(Exchange::Assistant {
            text: turn.text.clone(),
            tool_calls: turn.calls.clone(),
        });
        if turn.calls.is_empty() {
            if let Some(grant) = self.grant.take() {
                service.revoke_grant(grant);
            }
            self.note(now, ActivityKind::Note, "finished".into());
            self.state = AgentState::Finished { summary: text };
            return;
        }
        let count = u32::try_from(turn.calls.len()).unwrap_or(u32::MAX);
        if self.tool_calls.saturating_add(count) > self.limits.max_tool_calls {
            self.halt(
                service,
                host,
                AgentState::Stopped {
                    reason: format!("tool call limit of {} reached", self.limits.max_tool_calls),
                },
                now,
            );
            return;
        }
        self.tool_calls += count;
        self.queue.extend(turn.calls);
        self.state = AgentState::Working;
    }

    fn send_turn(&mut self, service: &mut AiService, host: &mut dyn ToolHost, now: Instant) {
        if self.iterations >= self.limits.max_iterations {
            self.halt(
                service,
                host,
                AgentState::Stopped {
                    reason: format!("iteration limit of {} reached", self.limits.max_iterations),
                },
                now,
            );
            return;
        }
        if let Some(revision) = self.debugger_revision {
            let current = host
                .ai_context(&ContextRequest::DebugSnapshot)
                .ok()
                .map(|item| item.revision);
            if current != Some(revision) {
                self.halt(
                    service,
                    host,
                    AgentState::Stopped {
                        reason:
                            "the debugger resumed, stopped or changed frame after the snapshot, \
                             so what the AI saw is out of date"
                                .into(),
                    },
                    now,
                );
                return;
            }
        }
        let plan = self.plan.clone().unwrap_or_default();
        let request = ModelRequest {
            system: Some(format!(
                "{AGENT_SYSTEM}\n\n{UNTRUSTED_NOTE} The same applies to <tool-output> elements."
            )),
            messages: vec![crate::ChatMessage {
                role: "user",
                content: format!("Objective:\n{}\n\nApproved plan:\n{plan}", self.objective),
            }],
            tools: self.tools.specs(),
            max_output_tokens: self.route.capabilities.output_tokens,
            exchanges: self.exchanges.clone(),
        };
        let paths: Vec<PathBuf> = self.files.iter().map(|f| self.scope.root.join(f)).collect();
        let step = self.iterations + 1;
        let prepared = match service.prepare_request(
            host,
            Purpose::Agent,
            &format!("Agent step {step}"),
            request,
            Operation::AgentRun,
            paths,
        ) {
            Ok(prepared) => prepared,
            Err(err) => {
                self.halt(
                    service,
                    host,
                    AgentState::Failed {
                        reason: err.to_string(),
                    },
                    now,
                );
                return;
            }
        };
        if prepared.body.len() > self.limits.max_context_bytes {
            self.halt(
                service,
                host,
                AgentState::Stopped {
                    reason: format!(
                        "context limit of {} KiB reached",
                        self.limits.max_context_bytes / 1024
                    ),
                },
                now,
            );
            return;
        }
        let estimated_input = estimate_tokens(&prepared.body);
        if self.usage.tokens() + estimated_input > self.limits.max_tokens {
            self.halt(
                service,
                host,
                AgentState::Stopped {
                    reason: format!("token limit of {} reached", self.limits.max_tokens),
                },
                now,
            );
            return;
        }
        match service.send_granted(host, prepared, now) {
            Ok(job) => {
                self.iterations = step;
                self.turn = Some(Turn {
                    job,
                    text: String::new(),
                    calls: Vec::new(),
                    usage: None,
                    estimated_input,
                    done: None,
                });
                self.state = AgentState::Working;
            }
            Err(err) => {
                let state = match err {
                    AiError::Denied(_) | AiError::Stale(_) | AiError::Disabled => {
                        AgentState::Stopped {
                            reason: err.to_string(),
                        }
                    }
                    _ => AgentState::Failed {
                        reason: err.to_string(),
                    },
                };
                self.halt(service, host, state, now);
            }
        }
    }

    fn begin_call(
        &mut self,
        service: &mut AiService,
        host: &mut dyn ToolHost,
        call: ToolCall,
        now: Instant,
    ) {
        self.next_call += 1;
        let id = self.next_call;
        let (def, input) = match self.tools.parse(&call) {
            Ok((def, input)) => (def.clone(), input),
            Err(err) => {
                self.audit.push(ToolAudit {
                    tool: call.name.clone(),
                    action: String::new(),
                    decision: format!("refused: {}", err.kind.label()),
                    outcome: err.message.clone(),
                    duration: Duration::ZERO,
                });
                self.note(
                    now,
                    ActivityKind::Tool,
                    format!("Refused a call to `{}`: {}", call.name, err.message),
                );
                self.results.push(ToolResult {
                    call_id: call.id,
                    content: err.to_json(),
                    is_error: true,
                });
                return;
            }
        };
        let mut flight = InFlight {
            id,
            call_id: call.id,
            def: def.clone(),
            input: input.clone(),
            started: now,
            deadline: None,
            decision: "allowed".into(),
        };
        let refuse = |run: &mut Self, flight: InFlight, err: ToolError| {
            run.in_flight = Some(flight);
            run.complete_call_with_decision(Err(err), now, true);
        };
        let new_files = input
            .paths()
            .into_iter()
            .filter(|p| !self.files.contains(*p))
            .count();
        if self.files.len() + new_files > self.limits.max_files {
            flight.decision = "refused: file limit".into();
            let err = ToolError::new(
                ToolErrorKind::Limit,
                format!("this run may touch at most {} files", self.limits.max_files),
            );
            refuse(self, flight, err);
            return;
        }
        self.note(
            now,
            ActivityKind::Tool,
            format!("{} {}", def.qualified(), input.summary()),
        );
        match def.access {
            ToolAccess::Read | ToolAccess::Propose => {}
            ToolAccess::Debugger => {
                let allowed = service.grants().has(
                    &self.scope,
                    &self.route.route,
                    self.route.endpoint.as_str(),
                    Operation::ShareDebuggerState,
                    now,
                );
                if !allowed {
                    flight.decision = "refused: no debugger permission".into();
                    let err = ToolError::new(
                        ToolErrorKind::Denied,
                        "the user has not allowed sharing debugger state with AI",
                    );
                    refuse(self, flight, err);
                    return;
                }
            }
            ToolAccess::Execute => {
                let ToolInput::RunTask(task) = &input else {
                    let err = ToolError::new(ToolErrorKind::InvalidInput, "not a task");
                    refuse(self, flight, err);
                    return;
                };
                match host.plan_execution(task) {
                    Ok(plan) => {
                        flight.decision = "waiting for your approval".into();
                        self.in_flight = Some(flight);
                        self.state = AgentState::NeedsApproval { call: id, plan };
                    }
                    Err(err) => {
                        flight.decision = format!("refused: {}", err.kind.label());
                        refuse(self, flight, err);
                    }
                }
                return;
            }
        }
        self.in_flight = Some(flight);
        match host.start_tool(id, &input, &def.limits, None) {
            Ok(ToolStart::Done(output)) => self.complete_call(host, Ok(output), now),
            Ok(ToolStart::Pending) => {
                if def.access == ToolAccess::Propose {
                    self.state = AgentState::ReviewingProposal { call: id };
                } else {
                    if let Some(flight) = self.in_flight.as_mut() {
                        flight.deadline = Some(now + def.limits.timeout);
                    }
                    self.state = AgentState::RunningTool {
                        call: id,
                        tool: def.qualified(),
                    };
                }
            }
            Err(err) => self.complete_call(host, Err(err), now),
        }
    }

    fn complete_call(
        &mut self,
        host: &dyn ToolHost,
        result: Result<ToolOutput, ToolError>,
        now: Instant,
    ) {
        // The permission is checked again before output reaches the model.
        let result = match (result, host.sharing_allowed()) {
            (Ok(_), Err(err)) => Err(ToolError::new(
                ToolErrorKind::Denied,
                format!("sharing stopped while the tool ran: {err}"),
            )),
            (Ok(_), Ok(())) if host.ai_scope().as_ref() != Some(&self.scope) => {
                Err(ToolError::new(
                    ToolErrorKind::Stale,
                    "the workspace or its permissions changed while the tool ran",
                ))
            }
            (result, _) => result,
        };
        self.complete_call_with_decision(result, now, false);
    }

    fn complete_call_with_decision(
        &mut self,
        result: Result<ToolOutput, ToolError>,
        now: Instant,
        refused: bool,
    ) {
        let Some(flight) = self.in_flight.take() else {
            return;
        };
        let duration = now.saturating_duration_since(flight.started);
        let (content, is_error, outcome) = match result {
            Ok(mut output) => {
                let cap = self
                    .limits
                    .max_tool_output_bytes
                    .min(flight.def.limits.max_output_bytes);
                let truncate = |output: &mut ToolOutput| {
                    if output.content.len() > cap {
                        let mut end = cap;
                        while !output.content.is_char_boundary(end) {
                            end -= 1;
                        }
                        output.content.truncate(end);
                        output.truncated = true;
                    }
                };
                // Every tool's output goes through the same heuristic
                // redaction as chat context before the model sees it:
                // bounded first, so the work is bounded, and again after,
                // because a replacement can be longer than what it hides.
                truncate(&mut output);
                let (redacted, redactions) = crate::context::redact(&output.content);
                output.content = redacted;
                truncate(&mut output);
                for file in &output.files {
                    self.files.insert(file.clone());
                }
                if let Some(revision) = output.debugger {
                    self.debugger_revision = Some(revision);
                }
                let outcome = format!(
                    "ok: {} items{}{}",
                    output.items,
                    if output.truncated { ", truncated" } else { "" },
                    match redactions {
                        0 => String::new(),
                        n => format!(", {n} redacted"),
                    }
                );
                (frame_output(&flight.def, &output), false, outcome)
            }
            Err(err) => {
                let outcome = err.to_string();
                (err.to_json(), true, outcome)
            }
        };
        self.note(
            now,
            ActivityKind::Tool,
            format!("{} -> {outcome}", flight.def.qualified()),
        );
        self.audit.push(ToolAudit {
            tool: flight.def.qualified(),
            action: flight.input.summary(),
            decision: if refused {
                flight.decision
            } else if flight.decision == "allowed" && is_error {
                "allowed".into()
            } else {
                flight.decision
            },
            outcome,
            duration,
        });
        self.results.push(ToolResult {
            call_id: flight.call_id,
            content,
            is_error,
        });
        if !self.state.is_terminal() {
            self.state = AgentState::Working;
        }
    }
}
