//! The AI service: routing, permission checks, scheduling and audit in one
//! place, used by the host through [`AiHost`].
//!
//! Flow: [`AiService::prepare`] builds the exact request and its preview
//! without any network traffic. [`AiService::send`] is the user's approval
//! of that preview: it re-checks the switch, configuration, workspace,
//! permission epoch and sharing permission, records a single-use grant for
//! exactly that request, creates the provider client on first use and
//! schedules the job. [`AiService::poll`] re-checks the host before every
//! delivery and cancels work whose permission ended.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::catalog::{self, Catalog};
use crate::commands::AiCommand;
use crate::context::{ContextBudget, ContextBundle, ContextEngine, Retrieved, UNTRUSTED_NOTE};
use crate::host::{AiHost, ContextRequest};
use crate::model::{Count, ModelRequest};
use crate::permission::{Denied, GrantId, Grants, Need, Operation, PathScope, WorkspaceScope};
use crate::registry::{AiProviderId, AiRegistry, Purpose, ResolvedRoute};
use crate::{
    AiAction, AiError, AiEvent, AiJob, AiLimits, AiProvider, CancelToken, ChatMessage, Timeouts,
    wire,
};

/// Interactive requests are ones the user is waiting for; background ones
/// (future automatic completion) run with lower limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Interactive,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerLimits {
    pub interactive: usize,
    pub background: usize,
    /// Accepted requests waiting for a slot.
    pub max_queued: usize,
    /// Whole-request deadline, from start to terminal event.
    pub total_deadline: Duration,
    /// Bounded audit history.
    pub max_audit: usize,
    /// Chunks waiting for the host per request.
    pub max_queued_events: usize,
    /// Retries of a failure that happened before any output.
    pub max_retries: u32,
    pub retry_backoff: Duration,
}

impl Default for SchedulerLimits {
    fn default() -> Self {
        Self {
            interactive: 2,
            background: 1,
            max_queued: 4,
            total_deadline: Duration::from_secs(180),
            max_audit: 200,
            max_queued_events: 64,
            max_retries: 1,
            retry_backoff: Duration::from_millis(500),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AiJobId(u64);

/// What the user asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instruction {
    /// Explain the shared code.
    Explain,
    /// A question in the user's words.
    Ask(String),
    /// A contextual command (Explain Symbol, Suggest Fix, …).
    Command(AiCommand),
    /// Change the shared code as described; answered with a strict edit
    /// proposal ([`crate::edit`]).
    Edit(String),
    /// An inline suggestion at the caret ([`crate::inline`]).
    Complete,
}

impl Instruction {
    pub fn title(&self) -> &str {
        match self {
            Instruction::Explain => AiAction::ExplainSelection.title(),
            Instruction::Ask(_) => "Ask AI",
            Instruction::Command(command) => command.title(),
            Instruction::Edit(_) => "Edit with AI",
            Instruction::Complete => "Inline suggestion",
        }
    }

    /// What kind of answer the request expects.
    pub fn answer(&self) -> Answer {
        match self {
            Instruction::Edit(_) => Answer::EditPlan,
            Instruction::Command(c) if c.proposes_edits() => Answer::EditPlan,
            Instruction::Complete => Answer::Inline,
            _ => Answer::Prose,
        }
    }
}

/// How a response is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Shown as text.
    Prose,
    /// Parsed strictly as an edit proposal and reviewed; never applied
    /// directly.
    EditPlan,
    /// Shown as ghost text, bounded.
    Inline,
}

/// Most output tokens asked for an inline suggestion.
pub const INLINE_OUTPUT_TOKENS: u32 = 256;

/// A request ready for the user's approval. [`Prepared::body`] is exactly
/// what is sent.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub title: String,
    pub request: ModelRequest,
    /// The serialized request body, byte for byte as sent.
    pub body: String,
    pub bundle: ContextBundle,
    pub route: ResolvedRoute,
    pub scope: WorkspaceScope,
    /// Sharing code, plus debugger state when that was asked for.
    pub operations: Vec<Operation>,
    paths: Vec<PathBuf>,
    sources: Vec<Retrieved>,
    pub kind: JobKind,
    /// Locally estimated input size, labelled as an estimate.
    pub estimated_input: Count,
    pub answer: Answer,
    /// What the user approves, captured when the preview was built. The
    /// public fields are for display; send refuses a request whose body,
    /// destination, scope, operations or files no longer match this.
    seal: Option<Seal>,
}

/// The parts of a [`Prepared`] request an approval is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seal {
    body: String,
    endpoint: String,
    route: String,
    kind: &'static str,
    generation: u64,
    scope: WorkspaceScope,
    operations: Vec<Operation>,
    paths: Vec<PathBuf>,
}

impl Seal {
    fn of(prepared: &Prepared) -> Self {
        Self {
            body: prepared.body.clone(),
            endpoint: prepared.route.endpoint.as_str().to_owned(),
            route: prepared.route.route.to_string(),
            kind: prepared.route.kind.label(),
            generation: prepared.route.generation,
            scope: prepared.scope.clone(),
            operations: prepared.operations.clone(),
            paths: prepared.paths.clone(),
        }
    }
}

impl Prepared {
    /// Capture what the preview shows; called once the request is built.
    fn sealed(mut self) -> Self {
        self.seal = Some(Seal::of(&self));
        self
    }

    /// Refuse a request that differs from its preview: a changed field, or
    /// a model request that no longer serializes to the previewed body.
    fn check_seal(&self) -> Result<(), AiError> {
        let body = wire::body(
            self.route.kind,
            self.route.route.model.as_str(),
            &self.route.capabilities,
            &self.request,
        )?;
        let current = Seal::of(self);
        if self.seal.as_ref() != Some(&current) || body != current.body {
            return Err(AiError::Stale(
                "the request changed after its preview; prepare it again".into(),
            ));
        }
        Ok(())
    }

    /// Provider, endpoint and model, as the preview shows them.
    pub fn destination(&self) -> String {
        format!(
            "{} at {}, model {}",
            self.route.kind.label(),
            self.route.endpoint,
            self.route.route.model
        )
    }

    /// Everything the user approves: destination, what was left out or
    /// redacted, and the exact body.
    pub fn preview(&self) -> String {
        let mut text = format!("Sent to {}\n", self.destination());
        for line in self.bundle.explanation() {
            text.push_str(&format!("- {line}\n"));
        }
        text.push_str(&format!(
            "- input size: {}\n\nRequest body:\n",
            self.estimated_input.label()
        ));
        text.push_str(&wire::pretty(&self.body));
        text
    }

    /// The operation this request is approved as (sharing code).
    pub fn operation(&self) -> Operation {
        self.operations[0]
    }

    /// Workspace files shared with the model and the revision each was
    /// shared at (document revision, or content fingerprint for files that
    /// are not open). Edit proposals may only touch these.
    pub fn shared_files(&self) -> Vec<(PathBuf, u64)> {
        let mut files: Vec<(PathBuf, u64)> = Vec::new();
        for source in &self.sources {
            if let Some(path) = &source.path
                && !files.iter().any(|(p, _)| p == path)
            {
                files.push((path.clone(), source.revision));
            }
        }
        files
    }
}

/// One line of the audit log. Holds no request text and no secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    pub job: AiJobId,
    pub at: Instant,
    pub operation: Operation,
    pub route: String,
    pub endpoint: String,
    pub bytes_sent: usize,
    pub grant: Option<GrantId>,
    pub outcome: String,
}

struct Running {
    job: Option<AiJob>,
    pending: Option<(Arc<dyn AiProvider>, ModelRequest, AiLimits)>,
    kind: JobKind,
    scope: WorkspaceScope,
    deadline: Option<Instant>,
    audit: usize,
}

pub struct AiService {
    registry: AiRegistry,
    grants: Grants,
    limits: SchedulerLimits,
    jobs: BTreeMap<AiJobId, Running>,
    queue: VecDeque<AiJobId>,
    audit: VecDeque<AuditRecord>,
    audit_base: usize,
    next_job: u64,
    waker: Arc<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for AiService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiService")
            .field("registry", &self.registry)
            .field("grants", &self.grants.len())
            .field("jobs", &self.jobs.len())
            .finish()
    }
}

impl AiService {
    /// No network traffic and no client creation happen here.
    pub fn new(
        registry: AiRegistry,
        limits: SchedulerLimits,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            registry,
            grants: Grants::default(),
            limits,
            jobs: BTreeMap::new(),
            queue: VecDeque::new(),
            audit: VecDeque::new(),
            audit_base: 0,
            next_job: 0,
            waker,
        }
    }

    pub fn registry(&self) -> &AiRegistry {
        &self.registry
    }

    pub fn is_enabled(&self) -> bool {
        self.registry.is_enabled()
    }

    /// The global switch. Turning AI off cancels every request and refuses
    /// new ones until it is turned on again.
    pub fn set_enabled(&mut self, enabled: bool) {
        if !enabled {
            self.cancel_all();
            self.grants.revoke_all();
        }
        self.registry.set_enabled(enabled);
    }

    /// Replace the configuration. Running requests are cancelled and
    /// earlier previews can no longer be sent.
    pub fn set_config(&mut self, config: crate::registry::AiConfig) -> Result<(), AiError> {
        self.registry.set_config(config)?;
        self.cancel_all();
        self.grants.revoke_all();
        Ok(())
    }

    /// Build the request for `action` and its exact preview. No network.
    pub fn prepare(
        &self,
        host: &dyn AiHost,
        purpose: Purpose,
        action: AiAction,
        context: &ContextRequest,
    ) -> Result<Prepared, AiError> {
        let AiAction::ExplainSelection = action;
        self.prepare_with(
            host,
            purpose,
            Instruction::Explain,
            std::slice::from_ref(context),
            &[],
            ContextBudget::default(),
        )
    }

    /// Build a request from an instruction, context requests and earlier
    /// conversation turns, through the context engine. No network.
    pub fn prepare_with(
        &self,
        host: &dyn AiHost,
        purpose: Purpose,
        instruction: Instruction,
        context: &[ContextRequest],
        history: &[ChatMessage],
        budget: ContextBudget,
    ) -> Result<Prepared, AiError> {
        let route = self.registry.route(purpose)?;
        host.sharing_allowed()
            .map_err(|e| AiError::Denied(e.to_string()))?;
        let scope = host
            .ai_scope()
            .ok_or_else(|| AiError::Denied("no workspace is open".into()))?;
        let answer = instruction.answer();
        let mut operations = vec![if answer == Answer::Inline {
            // Inline suggestions run only under the user's scoped opt-in.
            Operation::AutomaticCompletion
        } else {
            Operation::ShareSelection
        }];
        if context.contains(&ContextRequest::DebugSnapshot) {
            // Separate consent: checked here so the preview is not offered
            // without it, and again at send.
            self.debugger_consent(&scope, &route, Instant::now())?;
            operations.push(Operation::ShareDebuggerState);
        }
        let engine = ContextEngine::new(budget.for_window(route.capabilities.context_tokens));
        let (bundle, sources) = engine.assemble(host, &scope, context, &CancelToken::new())?;
        let needs_context = !matches!(instruction, Instruction::Ask(_));
        if bundle.pieces.is_empty() && needs_context {
            let why = bundle
                .omitted
                .iter()
                .map(|o| format!("{} ({})", o.what, o.reason))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(AiError::NoContext(if why.is_empty() {
                "select some text first".into()
            } else {
                format!("nothing can be shared: {why}")
            }));
        }
        let rendered = bundle.render();
        if rendered.chars().count() > route.limits.max_context_chars {
            return Err(AiError::NoContext(format!(
                "the context is larger than {} allows",
                route.route
            )));
        }
        let base = match &instruction {
            Instruction::Explain | Instruction::Command(_) => {
                "You explain source code to a software developer. Be concise and accurate. \
                 Do not propose file modifications unless asked."
            }
            Instruction::Ask(_) => {
                "You are a coding assistant inside a code editor. Be concise and accurate. \
                 Do not propose file modifications unless asked."
            }
            Instruction::Edit(_) => {
                "You propose source code changes inside a code editor. The user reviews every \
                 change before anything is applied."
            }
            Instruction::Complete => crate::inline::INLINE_SYSTEM,
        };
        let system = if answer == Answer::EditPlan {
            format!("{base}\n\n{}", crate::edit::EDIT_FORMAT)
        } else {
            base.to_owned()
        };
        let question = match &instruction {
            Instruction::Explain => "Explain this code.".to_owned(),
            Instruction::Ask(question) | Instruction::Edit(question) => question.trim().to_owned(),
            Instruction::Command(command) => command.question(),
            Instruction::Complete => "Complete the code at the marker.".to_owned(),
        };
        if question.is_empty() {
            return Err(AiError::NoContext("type a question first".into()));
        }
        let mut messages = history.to_vec();
        messages.push(ChatMessage {
            role: "user",
            content: if rendered.is_empty() {
                question
            } else {
                format!("{question}\n\n{rendered}")
            },
        });
        let request = ModelRequest {
            system: Some(format!("{system}\n\n{UNTRUSTED_NOTE}")),
            messages,
            tools: Vec::new(),
            max_output_tokens: if answer == Answer::Inline {
                Some(
                    route
                        .capabilities
                        .output_tokens
                        .map_or(INLINE_OUTPUT_TOKENS, |t| t.min(INLINE_OUTPUT_TOKENS)),
                )
            } else {
                route.capabilities.output_tokens
            },
            exchanges: Vec::new(),
        };
        let body = wire::body(
            route.kind,
            route.route.model.as_str(),
            &route.capabilities,
            &request,
        )?;
        let estimated_input = Count::Estimated(crate::context::estimate_tokens(&body));
        Ok(Prepared {
            title: instruction.title().to_owned(),
            paths: sources.iter().filter_map(|s| s.path.clone()).collect(),
            request,
            body,
            bundle,
            route,
            scope,
            operations,
            sources,
            kind: if answer == Answer::Inline {
                JobKind::Background
            } else {
                JobKind::Interactive
            },
            estimated_input,
            answer,
            seal: None,
        }
        .sealed())
    }

    /// A live grant to share debugger state for this workspace and route.
    fn debugger_consent(
        &self,
        scope: &WorkspaceScope,
        route: &ResolvedRoute,
        now: Instant,
    ) -> Result<(), AiError> {
        let covered = self.grants.has(
            scope,
            &route.route,
            route.endpoint.as_str(),
            Operation::ShareDebuggerState,
            now,
        );
        if covered {
            Ok(())
        } else {
            Err(AiError::Denied(
                "sharing debugger state needs its own permission; allow it for this session first"
                    .into(),
            ))
        }
    }

    /// Re-read every source; refuse if any changed after the preview.
    fn check_sources(&self, host: &dyn AiHost, prepared: &Prepared) -> Result<(), AiError> {
        for source in &prepared.sources {
            let item = host.ai_context(&source.request).map_err(|e| {
                AiError::Stale(format!(
                    "{} is no longer available: {e}",
                    source.request.describe()
                ))
            })?;
            if item.revision != source.revision
                || crate::context::fingerprint(&item.text) != source.fingerprint
            {
                return Err(AiError::Stale(format!(
                    "{} changed after the preview; prepare the request again",
                    source.request.describe()
                )));
            }
        }
        Ok(())
    }

    /// List the models a configured provider offers. Explicit user action
    /// only; blocking, so call it off the UI thread. Changes nothing.
    pub fn discover_models(
        &self,
        provider: &AiProviderId,
        cancel: &CancelToken,
    ) -> Result<Catalog, AiError> {
        if !self.registry.is_enabled() {
            return Err(AiError::Disabled);
        }
        let config = self
            .registry
            .provider(provider)
            .ok_or_else(|| AiError::NotConfigured(format!("unknown provider `{provider}`")))?;
        let secret = self.registry.provider_secret(config)?;
        catalog::list_models(config, secret.as_ref(), Timeouts::default(), cancel)
    }

    /// Send a prepared request: the user approved its preview. Every
    /// condition is checked again here.
    pub fn send(
        &mut self,
        host: &dyn AiHost,
        prepared: Prepared,
        now: Instant,
    ) -> Result<AiJobId, AiError> {
        if !self.registry.is_enabled() {
            return Err(AiError::Disabled);
        }
        if prepared.route.generation != self.registry.generation() {
            return Err(AiError::Stale(
                "the AI provider or model changed; prepare the request again".into(),
            ));
        }
        host.sharing_allowed()
            .map_err(|e| AiError::Denied(e.to_string()))?;
        if host.ai_scope().as_ref() != Some(&prepared.scope) {
            return Err(AiError::Stale(
                "the workspace or its permissions changed after the preview".into(),
            ));
        }
        prepared.check_seal()?;
        self.check_sources(host, &prepared)?;
        if prepared.operations.contains(&Operation::ShareDebuggerState) {
            self.debugger_consent(&prepared.scope, &prepared.route, now)?;
        }
        let endpoint = prepared.route.endpoint.as_str().to_owned();
        // The click on Send is a grant for exactly this request.
        self.grants
            .grant(
                prepared.scope.clone(),
                prepared.route.route.clone(),
                &endpoint,
                prepared.operation(),
                PathScope::Files(prepared.paths.clone()),
                now + Duration::from_secs(60),
                true,
            )
            .map_err(|e| AiError::Denied(e.to_string()))?;
        self.dispatch(prepared, now)
    }

    /// Send under an existing grant (scoped opt-ins such as automatic
    /// completion). Fails unless a matching grant exists.
    pub fn send_granted(
        &mut self,
        host: &dyn AiHost,
        prepared: Prepared,
        now: Instant,
    ) -> Result<AiJobId, AiError> {
        if !self.registry.is_enabled() {
            return Err(AiError::Disabled);
        }
        host.sharing_allowed()
            .map_err(|e| AiError::Denied(e.to_string()))?;
        if host.ai_scope().as_ref() != Some(&prepared.scope) {
            return Err(AiError::Stale(
                "the workspace or its permissions changed".into(),
            ));
        }
        self.check_sources(host, &prepared)?;
        self.dispatch(prepared, now)
    }

    /// Record a scoped grant the user chose (for example an automatic
    /// completion opt-in for one folder).
    #[allow(clippy::too_many_arguments)]
    pub fn grant(
        &mut self,
        scope: WorkspaceScope,
        route: &ResolvedRoute,
        operation: Operation,
        paths: PathScope,
        expires_at: Instant,
    ) -> Result<GrantId, Denied> {
        self.grants.grant(
            scope,
            route.route.clone(),
            route.endpoint.as_str(),
            operation,
            paths,
            expires_at,
            false,
        )
    }

    pub fn grants(&self) -> &Grants {
        &self.grants
    }

    /// Withdraw one grant (an agent run's, when it ends).
    pub fn revoke_grant(&mut self, id: GrantId) {
        self.grants.revoke(id);
    }

    /// Cancel a request without waiting for its outcome (an agent that
    /// stopped no longer reads it).
    pub fn abandon(&mut self, id: AiJobId) {
        self.cancel(id);
    }

    /// Build a request from an already assembled model request (agent
    /// turns), for [`send`](Self::send) or [`send_granted`](Self::send_granted)
    /// under `operation`. `paths` are the workspace files whose content
    /// it carries. No network.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_request(
        &self,
        host: &dyn AiHost,
        purpose: Purpose,
        title: &str,
        request: ModelRequest,
        operation: Operation,
        paths: Vec<PathBuf>,
    ) -> Result<Prepared, AiError> {
        let route = self.registry.route(purpose)?;
        host.sharing_allowed()
            .map_err(|e| AiError::Denied(e.to_string()))?;
        let scope = host
            .ai_scope()
            .ok_or_else(|| AiError::Denied("no workspace is open".into()))?;
        let body = wire::body(
            route.kind,
            route.route.model.as_str(),
            &route.capabilities,
            &request,
        )?;
        let estimated_input = Count::Estimated(crate::context::estimate_tokens(&body));
        Ok(Prepared {
            title: title.to_owned(),
            request,
            body,
            bundle: ContextBundle::default(),
            route,
            scope,
            operations: vec![operation],
            paths,
            sources: Vec::new(),
            kind: JobKind::Interactive,
            estimated_input,
            answer: Answer::Prose,
            seal: None,
        }
        .sealed())
    }

    /// Withdraw the user's grants for `operation`.
    pub fn revoke_operation(&mut self, operation: Operation) {
        self.grants.revoke_operation(operation);
    }

    fn dispatch(&mut self, prepared: Prepared, now: Instant) -> Result<AiJobId, AiError> {
        prepared.check_seal()?;
        if prepared.route.generation != self.registry.generation() {
            return Err(AiError::Stale("the AI provider or model changed".into()));
        }
        let endpoint = prepared.route.endpoint.as_str().to_owned();
        let mut grant = None;
        for operation in &prepared.operations {
            let need = Need {
                scope: &prepared.scope,
                route: &prepared.route.route,
                endpoint: &endpoint,
                operation: *operation,
                paths: if *operation == Operation::ShareDebuggerState {
                    &[]
                } else {
                    &prepared.paths
                },
            };
            let taken = self
                .grants
                .take(&need, now)
                .map_err(|e| AiError::Denied(e.to_string()))?;
            grant.get_or_insert(taken);
        }
        let running_of_kind = |kind| {
            self.jobs
                .values()
                .filter(|r| r.kind == kind && r.job.is_some())
                .count()
        };
        let limit = match prepared.kind {
            JobKind::Interactive => self.limits.interactive,
            JobKind::Background => self.limits.background,
        };
        let start_now = running_of_kind(prepared.kind) < limit;
        if !start_now && self.queue.len() >= self.limits.max_queued {
            return Err(AiError::Busy);
        }
        let client = self.registry.client(&prepared.route)?;
        self.next_job += 1;
        let id = AiJobId(self.next_job);
        let bytes_sent = prepared.body.len();
        self.push_audit(AuditRecord {
            job: id,
            at: now,
            operation: prepared.operation(),
            route: prepared.route.route.to_string(),
            endpoint,
            bytes_sent,
            grant,
            outcome: if start_now {
                "sent".into()
            } else {
                "queued".into()
            },
        });
        let audit = self.audit_base + self.audit.len() - 1;
        let limits = AiLimits {
            max_queued_events: self.limits.max_queued_events,
            max_output_bytes: prepared.route.limits.max_output_bytes,
            max_retries: self.limits.max_retries,
            retry_backoff: self.limits.retry_backoff,
            ..AiLimits::default()
        };
        let mut running = Running {
            job: None,
            pending: Some((client, prepared.request, limits)),
            kind: prepared.kind,
            scope: prepared.scope,
            deadline: None,
            audit,
        };
        if start_now {
            self.start(&mut running, now);
        } else {
            self.queue.push_back(id);
        }
        self.jobs.insert(id, running);
        Ok(id)
    }

    fn start(&self, running: &mut Running, now: Instant) {
        if let Some((client, request, limits)) = running.pending.take() {
            let waker = Arc::clone(&self.waker);
            running.job = Some(AiJob::spawn_model(client, request, limits, move || waker()));
            running.deadline = Some(now + self.limits.total_deadline);
        }
    }

    /// Cancel one request. Its terminal event still arrives through
    /// [`poll`](Self::poll).
    pub fn cancel(&mut self, id: AiJobId) {
        if let Some(running) = self.jobs.get_mut(&id) {
            // The user's cancel decides the outcome, even if the deadline
            // passes before the job reports back.
            running.deadline = None;
            match &running.job {
                Some(job) => job.cancel(),
                None => running.pending = None,
            }
        }
    }

    fn cancel_all(&mut self) {
        let ids: Vec<_> = self.jobs.keys().copied().collect();
        for id in ids {
            self.cancel(id);
        }
    }

    /// Deliver events, after re-checking the host. Work whose workspace,
    /// epoch or sharing permission changed is cancelled and its output is
    /// not delivered.
    pub fn poll(&mut self, host: &dyn AiHost, now: Instant) -> Vec<(AiJobId, AiEvent)> {
        let scope = host.ai_scope();
        let sharing = host.sharing_allowed().is_ok();
        self.grants.retain_scope(scope.as_ref());
        let mut out = Vec::new();
        let mut finished = Vec::new();
        for (id, running) in &mut self.jobs {
            let allowed = sharing && scope.as_ref() == Some(&running.scope);
            if !allowed {
                if let Some(job) = running.job.take() {
                    job.cancel();
                }
                running.pending = None;
                out.push((*id, AiEvent::Cancelled));
                finished.push((*id, "cancelled: permission changed".to_owned()));
                continue;
            }
            if running.job.is_none() && running.pending.is_none() {
                out.push((*id, AiEvent::Cancelled));
                finished.push((*id, "cancelled before start".to_owned()));
                continue;
            }
            let Some(job) = &running.job else { continue };
            if running.deadline.is_some_and(|d| now >= d) {
                job.cancel();
                running.job = None;
                out.push((
                    *id,
                    AiEvent::Failed("the request took too long and was stopped".into()),
                ));
                finished.push((*id, "timed out".to_owned()));
                continue;
            }
            while let Some(event) = job.try_next() {
                let terminal = event.is_terminal();
                if terminal {
                    finished.push((*id, outcome_label(&event)));
                }
                out.push((*id, event));
                if terminal {
                    break;
                }
            }
        }
        for (id, outcome) in finished {
            if let Some(running) = self.jobs.remove(&id)
                && let Some(record) = running
                    .audit
                    .checked_sub(self.audit_base)
                    .and_then(|i| self.audit.get_mut(i))
            {
                record.outcome = outcome;
            }
            self.queue.retain(|q| *q != id);
        }
        self.start_queued(now);
        out
    }

    fn start_queued(&mut self, now: Instant) {
        let mut index = 0;
        while index < self.queue.len() {
            let id = self.queue[index];
            let Some(kind) = self.jobs.get(&id).map(|r| r.kind) else {
                self.queue.remove(index);
                continue;
            };
            let limit = match kind {
                JobKind::Interactive => self.limits.interactive,
                JobKind::Background => self.limits.background,
            };
            let running = self
                .jobs
                .values()
                .filter(|r| r.kind == kind && r.job.is_some())
                .count();
            if running < limit {
                self.queue.remove(index);
                let mut entry = self.jobs.remove(&id).expect("queued job exists");
                self.start(&mut entry, now);
                self.jobs.insert(id, entry);
            } else {
                index += 1;
            }
        }
    }

    /// When [`poll`](Self::poll) must run next for deadlines, if any job
    /// is running. Events themselves wake the host through the waker.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.jobs.values().filter_map(|r| r.deadline).min()
    }

    pub fn active_jobs(&self) -> usize {
        self.jobs.len()
    }

    pub fn audit(&self) -> impl Iterator<Item = &AuditRecord> {
        self.audit.iter()
    }

    fn push_audit(&mut self, record: AuditRecord) {
        if self.audit.len() >= self.limits.max_audit.max(1) {
            self.audit.pop_front();
            self.audit_base += 1;
        }
        self.audit.push_back(record);
    }
}

fn outcome_label(event: &AiEvent) -> String {
    match event {
        AiEvent::Finished => "finished".into(),
        AiEvent::Cancelled => "cancelled".into(),
        // Error text comes from the adapter, which scrubs secrets.
        AiEvent::Failed(message) => format!("failed: {message}"),
        AiEvent::Chunk(_) | AiEvent::ToolCall(_) | AiEvent::Usage(_) | AiEvent::Stopped(_) => {
            "running".into()
        }
    }
}
