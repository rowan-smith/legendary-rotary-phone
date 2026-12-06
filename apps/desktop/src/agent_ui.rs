//! The agent panel and debugger sharing in the desktop app.
//!
//! The panel shows the objective, the plan to approve, every tool call and
//! its outcome, the files touched, usage against the limits and the
//! actual task results; it offers Stop at every state. The run advances
//! only while the app polls it (`AgentRun::tick`), never in the
//! background, and it acts only through the core's tool host
//! (`ide_core::ai_tools`): proposals open the normal review, and tasks
//! run only after the user approves the exact configuration.

use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use ide_ai::agent::{ActivityKind, AgentLimits, AgentRun, AgentState};
use ide_ai::commands::AiCommand;
use ide_ai::host::{AiHost, ContextRequest};
use ide_ai::permission::{Operation, PathScope};
use ide_ai::registry::Purpose;
use ide_core::Notice;
use ide_core::ai_tools::{AgentTools, ToolSession};

use super::{AxiomApp, Dialog};
use crate::workflows;

/// How long a debugger sharing permission lasts at most.
const DEBUGGER_GRANT: Duration = Duration::from_secs(8 * 60 * 60);

/// The agent panel's state.
#[derive(Default)]
pub(super) struct AgentPanel {
    pub open: bool,
    pub objective: String,
    pub accept_unknown_cost: bool,
    pub run: Option<AgentRun>,
    pub tools: AgentTools,
    /// The proposal call the open review belongs to.
    pub reviewing: Option<u64>,
}

enum AgentAction {
    Start,
    ApprovePlan,
    ApproveTask,
    DeclineTask,
    Review,
    Stop,
    Revoke,
    Close,
    New,
}

fn panel(
    ui: &mut egui::Ui,
    agent: &mut AgentPanel,
    cost_known: Option<bool>,
) -> Option<AgentAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.strong("AI Agent");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("Close").clicked() {
                action = Some(AgentAction::Close);
            }
        });
    });
    let Some(run) = &agent.run else {
        ui.label("Describe what the agent should do. It first proposes a plan; nothing from your workspace is sent until you approve it. Changes are proposals you review, and build or test tasks run only when you approve each one.");
        let field = ui.add(
            egui::TextEdit::multiline(&mut agent.objective)
                .desired_rows(3)
                .desired_width(f32::INFINITY),
        );
        workflows::named(field, "Agent objective");
        let limits = AgentLimits::default();
        ui.label(
            RichText::new(format!(
                "Limits: {} steps, {} tool calls, {} tokens, {} files, {} minutes.",
                limits.max_iterations,
                limits.max_tool_calls,
                limits.max_tokens,
                limits.max_files,
                limits.max_wall.as_secs() / 60
            ))
            .small(),
        );
        match cost_known {
            Some(false) => {
                ui.checkbox(
                    &mut agent.accept_unknown_cost,
                    "I accept that the cost of this run cannot be calculated (no prices configured, or usage not reported)",
                );
            }
            Some(true) => {}
            None => {
                ui.label("The agent needs an `agent` route in the [ai] settings, with a model marked as supporting tools.");
            }
        }
        if ui.button("Start").clicked() {
            action = Some(AgentAction::Start);
        }
        return action;
    };
    ui.label(RichText::new(run.objective()).strong());
    ui.label(RichText::new(format!("Sent to {}", run.destination())).small());
    ui.label(format!("State: {}", run.state().label()));
    let limits = run.limits();
    ui.label(
        RichText::new(format!(
            "Steps {}/{} · tool calls {}/{} · files {}/{} · {}",
            run.iterations(),
            limits.max_iterations,
            run.tool_calls(),
            limits.max_tool_calls,
            run.files().count(),
            limits.max_files,
            run.usage().summary(run.pricing())
        ))
        .small(),
    );
    match run.state() {
        AgentState::PlanReady { plan } => {
            ui.separator();
            ui.label(RichText::new("Proposed plan (the model's words)").strong());
            ui.add(egui::Label::new(plan.as_str()).wrap());
            ui.label("Approving lets the agent read files in this folder (not ignored or secret files) and send what it reads to the provider above.");
            ui.horizontal(|ui| {
                if ui.button("Approve plan").clicked() {
                    action = Some(AgentAction::ApprovePlan);
                }
                if ui.button("Stop").clicked() {
                    action = Some(AgentAction::Stop);
                }
            });
        }
        AgentState::NeedsApproval { plan, .. } => {
            ui.separator();
            ui.label(RichText::new(format!("Run “{}”?", plan.label)).strong());
            for detail in &plan.details {
                ui.label(format!("• {detail}"));
            }
            ui.label("It runs with your workspace trust. Its actual exit status and test results are reported back.");
            ui.horizontal(|ui| {
                if ui.button("Run task").clicked() {
                    action = Some(AgentAction::ApproveTask);
                }
                if ui.button("Decline").clicked() {
                    action = Some(AgentAction::DeclineTask);
                }
                if ui.button("Stop").clicked() {
                    action = Some(AgentAction::Stop);
                }
            });
        }
        AgentState::ReviewingProposal { .. } => {
            ui.separator();
            ui.label("The agent proposed changes. Nothing changes until you apply them.");
            ui.horizontal(|ui| {
                if ui.button("Review proposal").clicked() {
                    action = Some(AgentAction::Review);
                }
                if ui.button("Stop").clicked() {
                    action = Some(AgentAction::Stop);
                }
            });
        }
        AgentState::Finished { summary } => {
            ui.separator();
            ui.label(
                RichText::new("Summary (the model's words; task results below are actual)")
                    .strong(),
            );
            ui.add(egui::Label::new(summary.as_str()).wrap());
        }
        state if state.is_terminal() => {}
        _ => {
            ui.horizontal(|ui| {
                ui.spinner();
                if ui.button("Stop").clicked() {
                    action = Some(AgentAction::Stop);
                }
            });
        }
    }
    if !run.state().is_terminal()
        && ui
            .small_button("Revoke agent permission")
            .on_hover_text("Withdraw the permission you gave this run; it stops at once")
            .clicked()
    {
        action = Some(AgentAction::Revoke);
    }
    if run.state().is_terminal() && ui.button("New run").clicked() {
        action = Some(AgentAction::New);
    }
    ui.separator();
    ui.label(RichText::new("Activity").strong());
    egui::ScrollArea::vertical()
        .id_salt("agent-activity")
        .stick_to_bottom(true)
        .show(ui, |ui| {
            for entry in run.activity() {
                let prefix = match entry.kind {
                    ActivityKind::Model => "model",
                    ActivityKind::Tool => "tool",
                    ActivityKind::Decision => "you",
                    ActivityKind::Note => "note",
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "[{:>4}s {prefix}] {}",
                            entry.at.as_secs(),
                            entry.text
                        ))
                        .monospace(),
                    )
                    .wrap(),
                );
            }
            let files: Vec<&str> = run.files().collect();
            if !files.is_empty() {
                ui.label(RichText::new(format!("Files: {}", files.join(", "))).small());
            }
        });
    action
}

impl AxiomApp {
    pub(super) fn toggle_agent(&mut self) {
        self.agent.open = !self.agent.open;
    }

    pub(super) fn agent_panel(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let cost_known = self
            .ensure_ai_service(&ctx)
            .ok()
            .and(self.ai_service.as_ref())
            .and_then(|s| AgentRun::cost_known(s).ok());
        let Some(action) = panel(ui, &mut self.agent, cost_known) else {
            return;
        };
        self.agent_action(action, &ctx);
    }

    fn agent_action(&mut self, action: AgentAction, ctx: &egui::Context) {
        let now = Instant::now();
        match action {
            AgentAction::Close => {
                self.stop_agent("closed by you");
                self.agent.open = false;
            }
            AgentAction::New => {
                self.agent.run = None;
                self.agent.tools = AgentTools::default();
            }
            AgentAction::Start => {
                if let Err(message) = self.ensure_ai_service(ctx) {
                    self.notify(Notice::Info(format!("AI is not set up. {message}")));
                    return;
                }
                let Some(service) = self.ai_service.as_mut() else {
                    return;
                };
                let model = service
                    .registry()
                    .route(Purpose::Agent)
                    .map(|r| r.route.to_string())
                    .unwrap_or_default();
                match AgentRun::start(
                    service,
                    &self.ide,
                    &self.agent.objective,
                    AgentLimits::default(),
                    self.agent.accept_unknown_cost,
                    now,
                ) {
                    Ok(run) => {
                        self.agent.tools = AgentTools::new(&model);
                        self.agent.run = Some(run);
                    }
                    Err(err) => self.notify(Notice::Info(format!("The agent cannot start: {err}"))),
                }
            }
            AgentAction::ApprovePlan => self.with_agent(|run, service, host, now| {
                run.approve_plan(service, host, now)
                    .map_err(|e| e.to_string())
            }),
            AgentAction::ApproveTask => self.with_agent(|run, service, host, now| {
                run.approve_execution(service, host, now)
                    .map_err(|e| e.to_string())
            }),
            AgentAction::DeclineTask => self.with_agent(|run, service, host, now| {
                run.decline_execution(service, host, now);
                Ok(())
            }),
            AgentAction::Stop => self.stop_agent("stopped by you"),
            AgentAction::Revoke => {
                if let Some(service) = self.ai_service.as_mut() {
                    service.revoke_operation(Operation::AgentRun);
                }
                self.tick_agent(ctx);
            }
            AgentAction::Review => {
                let Some((call, proposal)) = self
                    .agent
                    .tools
                    .proposal_for_review()
                    .map(|(c, p)| (c, p.clone()))
                else {
                    return;
                };
                match self.ide.preview_proposal(&proposal) {
                    Ok(preview) => {
                        self.agent.reviewing = Some(call);
                        self.dialog = Some(Dialog::Review(Box::new(workflows::Review::new(
                            proposal, preview,
                        ))));
                    }
                    Err(conflicts) => {
                        let why = conflicts
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("; ");
                        self.agent
                            .tools
                            .resolve_proposal(call, Err(format!("it cannot be applied: {why}")));
                    }
                }
            }
        }
    }

    /// Run `f` with the run, the service and the core as tool host.
    fn with_agent(
        &mut self,
        f: impl FnOnce(
            &mut AgentRun,
            &mut ide_ai::service::AiService,
            &mut ToolSession<'_>,
            Instant,
        ) -> Result<(), String>,
    ) {
        let (Some(run), Some(service)) = (self.agent.run.as_mut(), self.ai_service.as_mut()) else {
            return;
        };
        let mut host = ToolSession {
            ide: &mut self.ide,
            tools: &mut self.agent.tools,
        };
        if let Err(err) = f(run, service, &mut host, Instant::now()) {
            self.notify(Notice::Info(format!("Agent: {err}")));
        }
    }

    pub(super) fn stop_agent(&mut self, reason: &str) {
        self.with_agent(|run, service, host, now| {
            run.stop(service, host, reason, now);
            Ok(())
        });
    }

    /// The user finished reviewing an agent proposal.
    pub(super) fn agent_review_done(&mut self, applied: Option<Vec<String>>) {
        let Some(call) = self.agent.reviewing.take() else {
            return;
        };
        self.agent.tools.resolve_proposal(
            call,
            applied.ok_or_else(|| "the user closed the review without applying it".to_owned()),
        );
    }

    /// Deliver an AI event to the agent, if it is the agent's.
    pub(super) fn agent_event(
        &mut self,
        job: ide_ai::service::AiJobId,
        event: &ide_ai::AiEvent,
    ) -> bool {
        match self.agent.run.as_mut() {
            Some(run) if run.job() == Some(job) => {
                run.on_event(job, event);
                true
            }
            _ => false,
        }
    }

    /// Advance the agent (limits, permissions, tool results, next step).
    pub(super) fn tick_agent(&mut self, ctx: &egui::Context) {
        if self
            .agent
            .run
            .as_ref()
            .is_none_or(|r| r.state().is_terminal())
        {
            return;
        }
        self.with_agent(|run, service, host, now| {
            run.tick(service, host, now);
            Ok(())
        });
        if let Some(deadline) = self.agent.run.as_ref().and_then(AgentRun::next_deadline) {
            ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
        }
        // Tool work (language server, tasks) finishes between frames.
        if self
            .agent
            .run
            .as_ref()
            .is_some_and(|r| matches!(r.state(), AgentState::RunningTool { .. }))
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    // ---- debugger sharing ------------------------------------------------------

    /// Routes that may receive debugger state once allowed.
    fn debugger_routes(&self) -> Vec<ide_ai::registry::ResolvedRoute> {
        let Some(service) = self.ai_service.as_ref() else {
            return Vec::new();
        };
        [Purpose::Chat, Purpose::Edit, Purpose::Agent]
            .into_iter()
            .filter_map(|p| service.registry().route(p).ok())
            .collect()
    }

    pub(super) fn debugger_shared(&self) -> bool {
        let (Some(service), Some(scope)) = (self.ai_service.as_ref(), self.ide.ai_scope()) else {
            return false;
        };
        self.debugger_routes().iter().any(|r| {
            service.grants().has(
                &scope,
                &r.route,
                r.endpoint.as_str(),
                Operation::ShareDebuggerState,
                Instant::now(),
            )
        })
    }

    /// Ask before any debugger state is shared; `then` runs afterwards.
    pub(super) fn offer_debugger_sharing(&mut self, then: Option<AiCommand>, ctx: &egui::Context) {
        if let Err(message) = self.ensure_ai_service(ctx) {
            self.notify(Notice::Info(format!("AI is not set up. {message}")));
            return;
        }
        let destinations: Vec<String> = self
            .debugger_routes()
            .iter()
            .map(|r| {
                format!(
                    "{} at {}, model {}",
                    r.kind.label(),
                    r.endpoint,
                    r.route.model
                )
            })
            .collect();
        if destinations.is_empty() || self.ide.ai_scope().is_none() {
            self.notify(Notice::Info(
                "Open a folder and configure an AI route first".into(),
            ));
            return;
        }
        self.dialog = Some(Dialog::AllowDebugger { destinations, then });
    }

    pub(super) fn allow_debugger_sharing(&mut self) {
        let Some(scope) = self.ide.ai_scope() else {
            return;
        };
        let routes = self.debugger_routes();
        let Some(service) = self.ai_service.as_mut() else {
            return;
        };
        for route in routes {
            if let Err(err) = service.grant(
                scope.clone(),
                &route,
                Operation::ShareDebuggerState,
                PathScope::Files(Vec::new()),
                Instant::now() + DEBUGGER_GRANT,
            ) {
                self.notify(Notice::Warning(err.to_string()));
                return;
            }
        }
        self.notify(Notice::Info(
            "Debugger state may be shared with AI when you ask, until you close Sorite, switch folders, change permissions or choose AI: Stop Sharing Debugger State.".into(),
        ));
    }

    pub(super) fn stop_debugger_sharing(&mut self) {
        if let Some(service) = self.ai_service.as_mut() {
            service.revoke_operation(Operation::ShareDebuggerState);
        }
        self.notify(Notice::Info(
            "Debugger state is no longer shared with AI".into(),
        ));
    }

    /// A debugger command: ask for the separate permission first.
    pub(super) fn debugger_command(&mut self, command: AiCommand, ctx: &egui::Context) {
        if self.ide.debug_snapshot().is_none() {
            self.notify(Notice::Info(format!(
                "{}: the debugger is not paused",
                command.title()
            )));
            return;
        }
        if self.ensure_ai_service(ctx).is_ok() && !self.debugger_shared() {
            self.offer_debugger_sharing(Some(command), ctx);
            return;
        }
        self.ai_command(command, ctx);
    }

    /// The paused state an answer was based on, to mark it out of date.
    pub(super) fn debugger_revision(&self) -> Option<u64> {
        self.ide
            .ai_context(&ContextRequest::DebugSnapshot)
            .ok()
            .map(|item| item.revision)
    }
}
