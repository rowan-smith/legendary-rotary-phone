//! AI in the desktop app: the chat panel, contextual commands, inline edit
//! proposals and inline (ghost text) suggestions.
//!
//! Everything goes through the shared `ide_ai::service::AiService` and the
//! core as `AiHost`: requests are prepared and previewed exactly, sent only
//! after the user's approval (or under the user's scoped inline opt-in),
//! and answers are text. Edit answers are parsed strictly and become a
//! normal review (the common transaction flow); nothing is applied or
//! saved without the user. Paths and URLs in answers are never trusted:
//! only workspace files that exist, are inside the folder and are not
//! ignored become links.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use ide_ai::commands::{AiCommand, CommandSite};
use ide_ai::context::{ContextBudget, ignored_reason};
use ide_ai::conversation::Conversation;
use ide_ai::edit::parse_edit_plan;
use ide_ai::host::ContextRequest;
use ide_ai::inline::{GhostKey, InlineLimits, clean_suggestion};
use ide_ai::permission::{Operation, PathScope};
use ide_ai::registry::{AiRegistry, Purpose, default_factory};
use ide_ai::service::{AiJobId, AiService, Answer, Instruction, Prepared, SchedulerLimits};
use ide_ai::{AiError, AiEvent, ChatMessage};
use ide_core::Notice;
use ide_core::config::{AI_HISTORY_BYTES, AI_HISTORY_TURNS};
use ide_core::keybindings::KeyChord;
use ide_core::transaction::{ChangeTarget, EditProposal, FileChange, ProposalSource, TextChange};

use super::{AxiomApp, Dialog, to_shortcut};
use crate::editor::GhostText;
use crate::workflows;

/// How long an inline opt-in lasts.
const INLINE_GRANT: Duration = Duration::from_secs(12 * 60 * 60);
/// Largest code block highlighted in a chat answer.
const HIGHLIGHT_LIMIT: usize = 64 * 1024;
/// Most links offered for one answer.
const MAX_LINKS: usize = 20;

/// A request the user started, kept so it can be retried (prepared again,
/// with fresh context, and previewed again).
#[derive(Debug, Clone)]
pub(super) struct Pending {
    pub instruction: Instruction,
    pub requests: Vec<ContextRequest>,
    pub purpose: Purpose,
    /// Send earlier turns of the conversation with it.
    pub with_history: bool,
    /// What the conversation shows for the user's turn.
    pub shown: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    User,
    Assistant,
    Note,
}

#[derive(Debug, Clone)]
pub(super) struct ChatTurn {
    pub role: Role,
    pub text: String,
}

#[derive(Debug, Clone)]
pub(super) struct Attachment {
    pub label: String,
    pub request: ContextRequest,
}

/// The chat panel's state.
pub(super) struct ChatPanel {
    pub open: bool,
    /// Chat (answers in words) or Edit (answers as a reviewable proposal).
    pub purpose: Purpose,
    pub input: String,
    pub file_input: String,
    pub attachments: Vec<Attachment>,
    pub turns: Vec<ChatTurn>,
    /// Earlier questions and answers sent as history; bounded.
    pub history: Conversation,
    pub history_loaded: bool,
    pub job: Option<AiJobId>,
    /// The request being answered (and retried on demand).
    pub pending: Option<Pending>,
    pub answer: Answer,
    /// Files shared with the running request, with their revisions.
    pub shared: Vec<(PathBuf, u64)>,
    pub model: String,
    pub sent_to: String,
    pub status: String,
    pub usage: Option<ide_ai::Usage>,
    pub pricing: Option<ide_ai::Pricing>,
    pub can_retry: bool,
    /// The paused debugger state the last answer was based on.
    pub debugger_revision: Option<u64>,
    /// Shown when that state is no longer current.
    pub debugger_note: Option<String>,
}

impl Default for ChatPanel {
    fn default() -> Self {
        Self {
            open: false,
            purpose: Purpose::Chat,
            input: String::new(),
            file_input: String::new(),
            attachments: Vec::new(),
            turns: Vec::new(),
            history: Conversation::new(AI_HISTORY_TURNS, AI_HISTORY_BYTES),
            history_loaded: false,
            job: None,
            pending: None,
            answer: Answer::Prose,
            shared: Vec::new(),
            model: String::new(),
            sent_to: String::new(),
            status: String::new(),
            usage: None,
            pricing: None,
            can_retry: false,
            debugger_revision: None,
            debugger_note: None,
        }
    }
}

pub(super) enum ChatAction {
    Send,
    Cancel,
    Retry,
    Clear,
    Close,
    Attach(AttachKind),
    AttachFile,
    Remove(usize),
    Open { path: PathBuf, line: Option<usize> },
    EnableAi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachKind {
    Selection,
    Symbol,
    Diagnostics,
    Search,
}

/// Why AI cannot be used right now, if it cannot.
pub(super) enum Setup {
    Ready,
    NotConfigured(String),
    Disabled,
}

/// Inline suggestion state for the active editor.
#[derive(Default)]
pub(super) struct InlineState {
    pub ghost: Option<Ghost>,
    /// An automatic request due after the typing pause, for this state.
    pub due: Option<(Instant, GhostKey)>,
}

pub(super) struct Ghost {
    pub key: GhostKey,
    pub job: Option<AiJobId>,
    pub raw: String,
    /// Shown text, once complete and cleaned.
    pub text: Option<String>,
}

// ---- panel widget ---------------------------------------------------------------

pub(super) fn chat_panel(
    ui: &mut egui::Ui,
    panel: &mut ChatPanel,
    setup: &Setup,
    root: Option<&Path>,
) -> Option<ChatAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.strong("AI Chat");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("Close").clicked() {
                action = Some(ChatAction::Close);
            }
            if ui
                .small_button("Clear")
                .on_hover_text("Clear the conversation")
                .clicked()
            {
                action = Some(ChatAction::Clear);
            }
        });
    });
    match setup {
        Setup::Ready => {}
        Setup::NotConfigured(message) => {
            ui.label(RichText::new("AI is not set up").strong());
            ui.label(message);
            ui.label(
                RichText::new("The rest of the editor works without it.")
                    .small()
                    .weak(),
            );
            return action;
        }
        Setup::Disabled => {
            ui.label(RichText::new("AI is turned off").strong());
            if ui.button("Turn AI On").clicked() {
                action = Some(ChatAction::EnableAi);
            }
            return action;
        }
    }
    ui.horizontal(|ui| {
        ui.label("Mode:");
        ui.radio_value(&mut panel.purpose, Purpose::Chat, "Ask");
        ui.radio_value(&mut panel.purpose, Purpose::Edit, "Propose edits");
    });
    if !panel.sent_to.is_empty() {
        ui.label(RichText::new(&panel.sent_to).small().weak());
    }
    if let Some(note) = &panel.debugger_note {
        ui.colored_label(ui.visuals().warn_fg_color, note);
    }
    if !panel.status.is_empty() {
        workflows::named(ui.label(RichText::new(&panel.status).small()), "AI status");
    }
    if let Some(usage) = &panel.usage {
        ui.label(
            RichText::new(usage.summary(panel.pricing.as_ref()))
                .small()
                .weak(),
        );
    }
    ui.separator();
    let input_height = 150.0;
    egui::ScrollArea::vertical()
        .id_salt("ai-conversation")
        .stick_to_bottom(true)
        .max_height((ui.available_height() - input_height).max(80.0))
        .show(ui, |ui| {
            for turn in &panel.turns {
                let (who, weak) = match turn.role {
                    Role::User => ("You", false),
                    Role::Assistant => ("AI", false),
                    Role::Note => ("Note", true),
                };
                ui.label(RichText::new(who).small().strong());
                if turn.role == Role::Assistant {
                    if let Some(link) = answer_view(ui, &turn.text, root) {
                        action = Some(link);
                    }
                } else {
                    let text = RichText::new(&turn.text);
                    ui.add(
                        egui::Label::new(if weak { text.weak() } else { text })
                            .selectable(true)
                            .wrap(),
                    );
                }
                ui.add_space(6.0);
            }
        });
    ui.separator();
    if !panel.attachments.is_empty() {
        ui.horizontal_wrapped(|ui| {
            for (index, attachment) in panel.attachments.iter().enumerate() {
                let response = ui
                    .small_button(format!("× {}", attachment.label))
                    .on_hover_text("Remove this attachment");
                if workflows::named(response, &format!("Remove {}", attachment.label)).clicked() {
                    action = Some(ChatAction::Remove(index));
                }
            }
        });
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Attach:").small());
        for (kind, label) in [
            (AttachKind::Selection, "Selection"),
            (AttachKind::Symbol, "Symbol"),
            (AttachKind::Diagnostics, "Diagnostics"),
            (AttachKind::Search, "Search results"),
        ] {
            if ui.small_button(label).clicked() {
                action = Some(ChatAction::Attach(kind));
            }
        }
    });
    ui.horizontal(|ui| {
        let file = ui.add(
            egui::TextEdit::singleline(&mut panel.file_input)
                .hint_text("path/in/folder")
                .desired_width(180.0),
        );
        workflows::named(file, "File to attach");
        if ui.small_button("Attach File").clicked() {
            action = Some(ChatAction::AttachFile);
        }
    });
    let input = ui.add(
        egui::TextEdit::multiline(&mut panel.input)
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .hint_text("Ask about the attached code…"),
    );
    workflows::named(input, "Message to AI");
    ui.horizontal(|ui| {
        if panel.job.is_some() {
            if ui.button("Cancel").clicked() {
                action = Some(ChatAction::Cancel);
            }
        } else if ui.button("Preview and Send…").clicked() {
            action = Some(ChatAction::Send);
        }
        if panel.job.is_none() && panel.can_retry && ui.button("Retry").clicked() {
            action = Some(ChatAction::Retry);
        }
    });
    action
}

/// An answer: prose as selectable text, fenced code as highlighted blocks
/// with Copy, and links only for validated workspace files.
fn answer_view(ui: &mut egui::Ui, text: &str, root: Option<&Path>) -> Option<ChatAction> {
    let mut action = None;
    let mut code_blocks = 0;
    for block in split_blocks(text) {
        match block {
            Block::Prose(prose) => {
                ui.add(egui::Label::new(prose).selectable(true).wrap());
            }
            Block::Code { tag, code } => {
                code_blocks += 1;
                let index = code_blocks;
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(if tag.is_empty() { "code" } else { tag })
                                .small()
                                .weak(),
                        );
                        let copy = ui.small_button("Copy");
                        if workflows::named(copy, &format!("Copy code block {index}")).clicked() {
                            ui.ctx().copy_text(code.to_owned());
                        }
                    });
                    let job = highlighted(ui, tag, code);
                    ui.add(egui::Label::new(job).selectable(true).wrap());
                });
            }
        }
    }
    if let Some(root) = root {
        let links = workspace_links(text, root);
        if !links.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Files:").small().weak());
                for (rel, line) in links {
                    let label = match line {
                        Some(line) => format!("{rel}:{line}"),
                        None => rel.clone(),
                    };
                    if ui.link(&label).clicked() {
                        action = Some(ChatAction::Open {
                            path: root.join(&rel),
                            line,
                        });
                    }
                }
            });
        }
    }
    action
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Block<'a> {
    Prose(&'a str),
    Code { tag: &'a str, code: &'a str },
}

/// Split Markdown-ish text into prose and fenced code blocks. An unclosed
/// fence (still streaming) is shown as code.
pub(super) fn split_blocks(text: &str) -> Vec<Block<'_>> {
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let prose = rest[..start].trim_matches('\n');
        if !prose.is_empty() {
            blocks.push(Block::Prose(prose));
        }
        let after = &rest[start + 3..];
        let (tag, body) = after.split_once('\n').unwrap_or((after, ""));
        match body.find("```") {
            Some(end) => {
                blocks.push(Block::Code {
                    tag: tag.trim(),
                    code: body[..end].trim_end_matches('\n'),
                });
                rest = &body[end + 3..];
            }
            None => {
                blocks.push(Block::Code {
                    tag: tag.trim(),
                    code: body.trim_end_matches('\n'),
                });
                rest = "";
            }
        }
    }
    let prose = rest.trim_matches('\n');
    if !prose.is_empty() {
        blocks.push(Block::Prose(prose));
    }
    blocks
}

fn highlighted(ui: &egui::Ui, tag: &str, code: &str) -> egui::text::LayoutJob {
    use ide_core::languages::syntax::{grammar_for_fence, highlight_snippet};
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let plain = ui.visuals().text_color();
    let format = |color| egui::TextFormat {
        font_id: font.clone(),
        color,
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::default();
    let spans = grammar_for_fence(tag)
        .map(|g| highlight_snippet(g, code, HIGHLIGHT_LIMIT))
        .unwrap_or_default();
    let dark = ui.visuals().dark_mode;
    let mut cursor = 0;
    for span in spans {
        let (start, end) = (span.bytes.start.max(cursor), span.bytes.end.min(code.len()));
        if start >= end || !code.is_char_boundary(start) || !code.is_char_boundary(end) {
            continue;
        }
        if start > cursor {
            job.append(&code[cursor..start], 0.0, format(plain));
        }
        job.append(
            &code[start..end],
            0.0,
            format(class_color(span.class, dark, plain)),
        );
        cursor = end;
    }
    if cursor < code.len() {
        job.append(&code[cursor..], 0.0, format(plain));
    }
    job
}

fn class_color(
    class: ide_core::languages::HighlightClass,
    dark: bool,
    plain: egui::Color32,
) -> egui::Color32 {
    use ide_core::languages::HighlightClass as C;
    let pick = |d: (u8, u8, u8), l: (u8, u8, u8)| {
        let (r, g, b) = if dark { d } else { l };
        egui::Color32::from_rgb(r, g, b)
    };
    match class {
        C::Keyword => pick((197, 134, 192), (175, 0, 219)),
        C::String => pick((206, 145, 120), (163, 21, 21)),
        C::Comment => pick((106, 153, 85), (0, 128, 0)),
        C::Number => pick((181, 206, 168), (9, 134, 88)),
        C::Function => pick((220, 220, 170), (121, 94, 38)),
        C::Type => pick((78, 201, 176), (38, 127, 153)),
        _ => plain,
    }
}

/// Workspace files named in `text` (as `path` or `path:line`) that exist
/// inside `root` and are not ignored or secret. Anything else, including
/// URLs and absolute paths, stays plain text.
pub(super) fn workspace_links(text: &str, root: &Path) -> Vec<(String, Option<usize>)> {
    let Ok(canonical_root) = std::fs::canonicalize(root) else {
        return Vec::new();
    };
    let mut links: Vec<(String, Option<usize>)> = Vec::new();
    for raw in text.split(|c: char| c.is_whitespace() || "`'\"()[]<>,".contains(c)) {
        let token = raw.trim_end_matches(['.', ':', ';']);
        if token.contains("://") || token.is_empty() || links.len() >= MAX_LINKS {
            continue;
        }
        let (path, line) = match token.rsplit_once(':') {
            Some((p, l)) if l.chars().all(|c| c.is_ascii_digit()) && !l.is_empty() => {
                (p, l.parse::<usize>().ok().filter(|l| *l > 0))
            }
            _ => (token, None),
        };
        let has_extension = Path::new(path).extension().is_some();
        if !has_extension || ide_ai::edit::check_relative(path).is_err() {
            continue;
        }
        if ignored_reason(path).is_some() {
            continue;
        }
        let full = root.join(path);
        let Ok(canonical) = std::fs::canonicalize(&full) else {
            continue;
        };
        if !canonical.starts_with(&canonical_root) || !canonical.is_file() {
            continue;
        }
        let rel = canonical
            .strip_prefix(&canonical_root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if ignored_reason(&rel).is_some() {
            continue;
        }
        if !links.iter().any(|(p, l)| *p == rel && *l == line) {
            links.push((rel, line));
        }
    }
    links
}

// ---- app integration --------------------------------------------------------------

impl AxiomApp {
    /// The AI service, created from the global settings the first time it
    /// is needed. No provider is contacted here.
    pub(super) fn ensure_ai_service(&mut self, ctx: &egui::Context) -> Result<(), String> {
        if self.ai_service.is_none() {
            let Some(settings) = self.ide.settings().ai.clone() else {
                return Err(format!(
                    "Add an [ai] section to {} (see the AI documentation).",
                    self.ide.config_paths().settings().display()
                ));
            };
            let config = settings.to_config().map_err(|e| e.to_string())?;
            let registry =
                AiRegistry::new(config, default_factory(), Arc::new(ide_ai::process_env))
                    .map_err(|e| e.to_string())?;
            let ctx = ctx.clone();
            self.ai_service = Some(AiService::new(
                registry,
                SchedulerLimits::default(),
                Arc::new(move || ctx.request_repaint()),
            ));
        }
        Ok(())
    }

    pub(super) fn ai_setup(&mut self, ctx: &egui::Context) -> Setup {
        match self.ensure_ai_service(ctx) {
            Err(message) => Setup::NotConfigured(message),
            Ok(()) if self.ai_service.as_ref().is_some_and(AiService::is_enabled) => Setup::Ready,
            Ok(()) => Setup::Disabled,
        }
    }

    /// The global AI switch: off cancels running requests and drops
    /// suggestions at once.
    pub(super) fn set_ai_enabled(&mut self, enabled: bool) {
        self.ide.set_ai_enabled(enabled);
        if let Some(service) = &mut self.ai_service {
            service.set_enabled(enabled);
        }
        if !enabled {
            self.drop_ghost();
        }
    }

    fn load_history(&mut self) {
        if self.chat.history_loaded {
            return;
        }
        self.chat.history_loaded = true;
        if self
            .ide
            .settings()
            .ai
            .as_ref()
            .is_some_and(|a| a.keep_history)
        {
            self.chat.history = ide_core::config::load_ai_history(self.ide.config_paths());
            for turn in self.chat.history.turns() {
                self.chat.turns.push(ChatTurn {
                    role: Role::User,
                    text: turn.question.clone(),
                });
                self.chat.turns.push(ChatTurn {
                    role: Role::Assistant,
                    text: turn.answer.clone(),
                });
            }
        }
    }

    pub(super) fn toggle_chat(&mut self) {
        self.chat.open = !self.chat.open;
        if self.chat.open {
            self.load_history();
        }
    }

    /// Where the user is, for contextual commands.
    fn command_site(
        &self,
        action: Option<ide_core::languages::provider::TaskAction>,
    ) -> CommandSite {
        let doc = self.active.and_then(|id| self.ide.document(id));
        let last_run = action.and_then(|action| {
            self.ide
                .task_runs()
                .into_iter()
                .filter(|r| r.action == action && r.state.is_finished())
                .max_by_key(|r| r.id.0)
                .map(|r| r.id.0)
        });
        CommandSite {
            document: doc.map(|d| d.id.as_u64()),
            line: doc.map(|d| {
                u32::try_from(d.text.char_to_line(d.selection.head) + 1).unwrap_or(u32::MAX)
            }),
            has_selection: doc.is_some_and(|d| !d.selection.is_empty()),
            last_run,
        }
    }

    /// Run a contextual command: build its context and open the preview.
    pub(super) fn ai_command(&mut self, command: AiCommand, ctx: &egui::Context) {
        use ide_core::languages::provider::TaskAction;
        let action = match command {
            AiCommand::ExplainBuildFailure => Some(TaskAction::Build),
            AiCommand::ExplainTestFailure => Some(TaskAction::Test),
            _ => None,
        };
        let site = self.command_site(action);
        match command.context(&site) {
            Ok(requests) => self.start_request(
                Pending {
                    instruction: Instruction::Command(command),
                    requests,
                    purpose: command.purpose(),
                    with_history: false,
                    shown: command.title().to_owned(),
                },
                ctx,
            ),
            Err(reason) => self.notify(Notice::Info(format!("{}: {reason}", command.title()))),
        }
    }

    /// Inline edit of the selection, from an instruction.
    pub(super) fn ai_edit_selection(&mut self, instruction: String, ctx: &egui::Context) {
        let Some(doc) = self.active else {
            self.notify(Notice::Info("Open a document and select code first".into()));
            return;
        };
        let site = self.command_site(None);
        let mut requests = Vec::new();
        if site.has_selection {
            requests.push(ContextRequest::Selection {
                document: doc.as_u64(),
            });
        }
        requests.push(ContextRequest::Document {
            document: doc.as_u64(),
            around_line: site.line,
        });
        self.start_request(
            Pending {
                shown: format!("Edit: {instruction}"),
                instruction: Instruction::Edit(instruction),
                requests,
                purpose: Purpose::Edit,
                with_history: false,
            },
            ctx,
        );
    }

    /// Prepare `pending` and show its exact preview.
    pub(super) fn start_request(&mut self, pending: Pending, ctx: &egui::Context) {
        if let Setup::NotConfigured(message) = self.ai_setup(ctx) {
            self.notify(Notice::Info(format!("AI is not set up. {message}")));
            return;
        }
        self.load_history();
        let history: Vec<ChatMessage> = if pending.with_history {
            self.chat.history.messages()
        } else {
            Vec::new()
        };
        let Some(service) = self.ai_service.as_ref() else {
            return;
        };
        let result = service.prepare_with(
            &self.ide,
            pending.purpose,
            pending.instruction.clone(),
            &pending.requests,
            &history,
            ContextBudget::default(),
        );
        match result {
            Ok(prepared) => {
                self.dialog = Some(Dialog::AiPreview {
                    prepared: Box::new(prepared),
                    pending: Box::new(pending),
                });
            }
            Err(AiError::Disabled) => self.notify(Notice::Info(
                "AI is turned off. Turn it on in View > AI Enabled.".into(),
            )),
            Err(AiError::NoContext(why)) => {
                self.notify(Notice::Info(format!("Nothing to send: {why}")))
            }
            Err(err) => self.notify(Notice::Info(format!("AI is unavailable here: {err}"))),
        }
    }

    /// The user approved the preview.
    pub(super) fn send_prepared(&mut self, prepared: Prepared, pending: Pending) {
        let destination = prepared.destination();
        let shared = prepared.shared_files();
        let answer = prepared.answer;
        let pricing = prepared.route.pricing.clone();
        let model = prepared.route.route.model.to_string();
        let debugger = prepared
            .operations
            .contains(&Operation::ShareDebuggerState)
            .then(|| self.debugger_revision())
            .flatten();
        let result = match &mut self.ai_service {
            Some(service) => service.send(&self.ide, prepared, Instant::now()),
            None => Err(AiError::Disabled),
        };
        match result {
            Ok(job) => {
                let chat = &mut self.chat;
                chat.open = true;
                chat.turns.push(ChatTurn {
                    role: Role::User,
                    text: pending.shown.clone(),
                });
                chat.turns.push(ChatTurn {
                    role: Role::Assistant,
                    text: String::new(),
                });
                chat.job = Some(job);
                chat.pending = Some(pending);
                chat.answer = answer;
                chat.shared = shared;
                chat.model = model;
                chat.sent_to = format!("Sent to {destination}");
                chat.status = if answer == Answer::EditPlan {
                    "Preparing a proposal…".into()
                } else {
                    "Receiving…".into()
                };
                chat.usage = None;
                chat.pricing = pricing;
                chat.can_retry = false;
                chat.debugger_revision = debugger;
                chat.debugger_note = debugger.map(|_| {
                    "Debugger answer: observed values come from the paused program, predictions from Sorite; anything else is the AI's hypothesis.".to_owned()
                });
            }
            // Sharing turned off, workspace switched, settings changed, a
            // source edited or AI switched off while the preview was open.
            Err(err) => self.notify(Notice::Info(format!("Not sent: {err}"))),
        }
    }

    pub(super) fn ai_panel(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let setup = self.ai_setup(&ctx);
        let root = self.ide.workspace().map(|w| w.root().to_path_buf());
        if let Some(revision) = self.chat.debugger_revision
            && self.debugger_revision() != Some(revision)
        {
            self.chat.debugger_note = Some(
                "Out of date: the debugger resumed, stopped or changed frame after this answer was requested.".into(),
            );
        }
        let Some(action) = chat_panel(ui, &mut self.chat, &setup, root.as_deref()) else {
            return;
        };
        self.chat_action(action, &ctx);
    }

    fn chat_action(&mut self, action: ChatAction, ctx: &egui::Context) {
        match action {
            ChatAction::Send => {
                let text = self.chat.input.trim().to_owned();
                let mut requests: Vec<ContextRequest> = self
                    .chat
                    .attachments
                    .iter()
                    .map(|a| a.request.clone())
                    .collect();
                let instruction = match self.chat.purpose {
                    Purpose::Edit => {
                        if requests.is_empty()
                            && let Some(doc) = self.active
                        {
                            requests.push(ContextRequest::Document {
                                document: doc.as_u64(),
                                around_line: self.command_site(None).line,
                            });
                        }
                        Instruction::Edit(text.clone())
                    }
                    _ => Instruction::Ask(text.clone()),
                };
                if text.is_empty() {
                    self.notify(Notice::Info("Type a message first".into()));
                    return;
                }
                let labels: Vec<String> = self
                    .chat
                    .attachments
                    .iter()
                    .map(|a| a.label.clone())
                    .collect();
                let shown = if labels.is_empty() {
                    text
                } else {
                    format!("{text}\n[attached: {}]", labels.join(", "))
                };
                let purpose = self.chat.purpose;
                self.start_request(
                    Pending {
                        instruction,
                        requests,
                        purpose,
                        with_history: purpose == Purpose::Chat,
                        shown,
                    },
                    ctx,
                );
            }
            ChatAction::Cancel => {
                if let (Some(job), Some(service)) = (self.chat.job, &mut self.ai_service) {
                    service.cancel(job);
                }
            }
            ChatAction::Retry => {
                if let Some(pending) = self.chat.pending.clone() {
                    self.start_request(pending, ctx);
                }
            }
            ChatAction::Clear => {
                if let (Some(job), Some(service)) = (self.chat.job, &mut self.ai_service) {
                    service.cancel(job);
                }
                self.chat.turns.clear();
                self.chat.history.clear();
                self.chat.pending = None;
                self.chat.can_retry = false;
                self.chat.status.clear();
                self.chat.usage = None;
                if let Err(err) = ide_core::config::clear_ai_history(self.ide.config_paths()) {
                    self.notify(Notice::Warning(format!("History not cleared: {err}")));
                }
            }
            ChatAction::Close => {
                if let (Some(job), Some(service)) = (self.chat.job, &mut self.ai_service) {
                    service.cancel(job);
                }
                self.chat.open = false;
            }
            ChatAction::Attach(kind) => self.attach(kind),
            ChatAction::AttachFile => {
                let input = self.chat.file_input.trim().to_owned();
                if input.is_empty() {
                    return;
                }
                let request = ContextRequest::File {
                    path: PathBuf::from(&input),
                };
                // Checked now so a refused file is explained at once; checked
                // again when the request is prepared and sent.
                match ide_ai::host::AiHost::ai_context(&self.ide, &request) {
                    Ok(_) => {
                        self.chat.attachments.push(Attachment {
                            label: input,
                            request,
                        });
                        self.chat.file_input.clear();
                    }
                    Err(err) => self.notify(Notice::Info(format!("Cannot attach {input}: {err}"))),
                }
            }
            ChatAction::Remove(index) => {
                if index < self.chat.attachments.len() {
                    self.chat.attachments.remove(index);
                }
            }
            ChatAction::Open { path, line } => match self.ide.open_file(&path) {
                Ok(doc) => {
                    self.show_document(doc);
                    if let Some(line) = line {
                        self.ide.go_to_line(doc, line, None);
                    }
                    self.views.entry(doc).or_default().scroll_to_caret = true;
                }
                Err(err) => self.notify(Notice::Warning(err.to_string())),
            },
            ChatAction::EnableAi => self.set_ai_enabled(true),
        }
    }

    fn attach(&mut self, kind: AttachKind) {
        let site = self.command_site(None);
        let document = site.document;
        let (label, request) = match (kind, document) {
            (AttachKind::Search, _) => ("search results".to_owned(), ContextRequest::SearchResults),
            (_, None) => {
                self.notify(Notice::Info("Open a document first".into()));
                return;
            }
            (AttachKind::Selection, Some(document)) => (
                "selection".to_owned(),
                ContextRequest::Selection { document },
            ),
            (AttachKind::Symbol, Some(document)) => {
                let line = site.line.unwrap_or(1);
                (
                    format!("symbol at line {line}"),
                    ContextRequest::SymbolAt { document, line },
                )
            }
            (AttachKind::Diagnostics, Some(document)) => (
                "diagnostics".to_owned(),
                ContextRequest::Diagnostics {
                    document: Some(document),
                },
            ),
        };
        match ide_ai::host::AiHost::ai_context(&self.ide, &request) {
            Ok(_) => {
                if !self.chat.attachments.iter().any(|a| a.request == request) {
                    self.chat.attachments.push(Attachment { label, request });
                }
            }
            Err(err) => self.notify(Notice::Info(format!("Cannot attach {label}: {err}"))),
        }
    }

    /// Deliver AI events to the chat panel and the inline suggestion.
    pub(super) fn process_ai_events(&mut self, ctx: &egui::Context) {
        let Some(service) = &mut self.ai_service else {
            return;
        };
        let now = Instant::now();
        let events = service.poll(&self.ide, now);
        if let Some(deadline) = service.next_deadline() {
            ctx.request_repaint_after(deadline.saturating_duration_since(now));
        }
        for (job, event) in events {
            if self.agent_event(job, &event) {
                continue;
            }
            if self.chat.job == Some(job) {
                self.chat_event(event);
            } else if self.inline.ghost.as_ref().and_then(|g| g.job) == Some(job) {
                self.ghost_event(event);
            }
        }
        self.tick_agent(ctx);
    }

    fn chat_event(&mut self, event: AiEvent) {
        let chat = &mut self.chat;
        fn reply(chat: &mut ChatPanel) -> Option<&mut String> {
            chat.turns
                .last_mut()
                .filter(|t| t.role == Role::Assistant)
                .map(|t| &mut t.text)
        }
        match event {
            AiEvent::Chunk(text) => {
                if let Some(reply) = reply(chat) {
                    reply.push_str(&text);
                }
            }
            AiEvent::Usage(usage) => chat.usage = Some(usage),
            // No tools are offered in chat; the adapter validated it.
            AiEvent::ToolCall(_) => {}
            AiEvent::Stopped(ide_ai::StopReason::EndTurn) => {}
            AiEvent::Stopped(reason) => {
                chat.turns.push(ChatTurn {
                    role: Role::Note,
                    text: format!("The answer stopped early: {}", reason.label()),
                });
            }
            AiEvent::Finished => {
                chat.job = None;
                chat.status = "Done".into();
                chat.can_retry = true;
                self.finish_answer();
            }
            AiEvent::Cancelled => {
                chat.job = None;
                chat.status = "Cancelled".into();
                chat.can_retry = true;
            }
            AiEvent::Failed(message) => {
                chat.job = None;
                chat.status = format!("Failed: {message}");
                chat.can_retry = true;
            }
        }
    }

    /// A complete answer: remembered (prose) or reviewed (edit proposal).
    fn finish_answer(&mut self) {
        let answer_text = self
            .chat
            .turns
            .iter()
            .rev()
            .find(|t| t.role == Role::Assistant)
            .map(|t| t.text.clone())
            .unwrap_or_default();
        let Some(pending) = self.chat.pending.clone() else {
            return;
        };
        match self.chat.answer {
            Answer::Prose | Answer::Inline => {
                if pending.with_history {
                    self.chat.history.push(&pending.shown, &answer_text);
                    if self
                        .ide
                        .settings()
                        .ai
                        .as_ref()
                        .is_some_and(|a| a.keep_history)
                        && let Err(err) = ide_core::config::save_ai_history(
                            self.ide.config_paths(),
                            &self.chat.history,
                        )
                    {
                        self.notify(Notice::Warning(format!("History not saved: {err}")));
                    }
                }
            }
            Answer::EditPlan => {
                let plan = match parse_edit_plan(&answer_text) {
                    Ok(plan) => plan,
                    Err(err) => {
                        self.chat.turns.push(ChatTurn {
                            role: Role::Note,
                            text: format!("Nothing to review: {err}. Nothing was changed."),
                        });
                        return;
                    }
                };
                let title = format!("AI: {}", pending.instruction.title());
                match self.ide.proposal_from_plan(
                    &title,
                    &self.chat.model,
                    &plan,
                    &self.chat.shared,
                ) {
                    Ok(proposal) => {
                        self.chat.turns.push(ChatTurn {
                            role: Role::Note,
                            text: "Proposal opened for review.".into(),
                        });
                        self.review(proposal);
                    }
                    Err(problems) => self.chat.turns.push(ChatTurn {
                        role: Role::Note,
                        text: format!(
                            "The proposal was refused and nothing was changed:\n- {}",
                            problems.join("\n- ")
                        ),
                    }),
                }
            }
        }
    }

    // ---- inline suggestions ----------------------------------------------------

    fn inline_settings(&self) -> ide_core::config::AiInlineSettings {
        self.ide
            .settings()
            .ai
            .as_ref()
            .map(|a| a.inline.clone())
            .unwrap_or_default()
    }

    /// The key a suggestion for the active editor would have now.
    fn ghost_key(&self) -> Option<GhostKey> {
        let doc = self.ide.document(self.active?)?;
        let service = self.ai_service.as_ref()?;
        let range = doc.selection.range();
        Some(GhostKey {
            document: doc.id.as_u64(),
            revision: doc.revision().0,
            caret: doc.selection.head,
            selection: (range.start, range.end),
            generation: service.registry().generation(),
            epoch: self.ide.permission_epoch(),
        })
    }

    pub(super) fn drop_ghost(&mut self) {
        if let Some(ghost) = self.inline.ghost.take()
            && let (Some(job), Some(service)) = (ghost.job, &mut self.ai_service)
        {
            service.cancel(job);
        }
        self.inline.due = None;
    }

    /// The ghost text to draw in the active editor, if it is current.
    pub(super) fn ghost_view(&mut self) -> Option<GhostText> {
        let current = self.ghost_key();
        let stale = self
            .inline
            .ghost
            .as_ref()
            .is_some_and(|g| Some(&g.key) != current.as_ref());
        if stale || !self.ide.ai_enabled() {
            // Edited, moved, closed, switched, settings or permission changed.
            self.drop_ghost();
        }
        let ghost = self.inline.ghost.as_ref()?;
        let text = ghost.text.clone()?;
        let settings = self.inline_settings();
        let accept = KeyChord::parse(&settings.accept_key)
            .ok()
            .and_then(|c| to_shortcut(&c))
            .unwrap_or(egui::KeyboardShortcut::new(
                egui::Modifiers::NONE,
                egui::Key::Tab,
            ));
        let dismiss = KeyChord::parse(&settings.dismiss_key)
            .ok()
            .and_then(|c| to_shortcut(&c))
            .unwrap_or(egui::KeyboardShortcut::new(
                egui::Modifiers::NONE,
                egui::Key::Escape,
            ));
        Some(GhostText {
            offset: ghost.key.caret,
            text,
            accept,
            dismiss,
        })
    }

    /// After the editor ran: accept, dismiss, or schedule an automatic
    /// request after a typing pause. No polling: one repaint is scheduled
    /// for the end of the pause.
    pub(super) fn inline_after_editor(
        &mut self,
        output: &crate::editor::EditorOutput,
        ctx: &egui::Context,
    ) {
        if output.ghost_accept {
            self.accept_ghost();
            return;
        }
        if output.ghost_dismiss {
            self.drop_ghost();
            return;
        }
        let now = Instant::now();
        if output.typed
            && self.inline_auto_allowed()
            && let Some(key) = self.ghost_key()
        {
            let delay = self.inline_settings().debounce();
            self.inline.due = Some((now + delay, key));
            ctx.request_repaint_after(delay);
        }
        if let Some((due, key)) = self.inline.due.clone() {
            if Some(&key) != self.ghost_key().as_ref() {
                // Typing or moving goes on: wait for the next pause.
                if !output.typed {
                    self.inline.due = None;
                }
            } else if now >= due {
                self.inline.due = None;
                self.request_inline(false);
            } else {
                ctx.request_repaint_after(due - now);
            }
        }
    }

    fn inline_route(&self) -> Option<ide_ai::registry::ResolvedRoute> {
        self.ai_service
            .as_ref()?
            .registry()
            .route(Purpose::Inline)
            .ok()
    }

    fn inline_granted(&self) -> bool {
        let (Some(service), Some(route), Some(scope)) = (
            self.ai_service.as_ref(),
            self.inline_route(),
            ide_ai::host::AiHost::ai_scope(&self.ide),
        ) else {
            return false;
        };
        service.grants().has(
            &scope,
            &route.route,
            route.endpoint.as_str(),
            Operation::AutomaticCompletion,
            Instant::now(),
        )
    }

    fn inline_auto_allowed(&self) -> bool {
        let settings = self.inline_settings();
        if !settings.auto || !self.inline_granted() {
            return false;
        }
        let local = self
            .inline_route()
            .is_some_and(|r| r.endpoint.is_loopback());
        local || settings.auto_remote
    }

    /// Ask for a suggestion at the caret. `manual` is the user's explicit
    /// trigger; it still needs the folder's inline opt-in.
    pub(super) fn request_inline(&mut self, manual: bool) {
        let ctx_needed = self.ai_service.is_none();
        if ctx_needed {
            return;
        }
        if !self.inline_granted() {
            if manual {
                self.offer_inline_opt_in();
            }
            return;
        }
        let (Some(key), Some(doc)) = (self.ghost_key(), self.active) else {
            return;
        };
        if self.inline.ghost.as_ref().is_some_and(|g| g.key == key) {
            return; // already asked for exactly this state
        }
        self.drop_ghost();
        let Some(service) = self.ai_service.as_mut() else {
            return;
        };
        let budget = ContextBudget {
            max_items: 1,
            max_bytes: 16 * 1024,
            ..ContextBudget::default()
        };
        let prepared = service.prepare_with(
            &self.ide,
            Purpose::Inline,
            Instruction::Complete,
            &[ContextRequest::Caret {
                document: doc.as_u64(),
                offset: key.caret,
            }],
            &[],
            budget,
        );
        let result = prepared.and_then(|p| service.send_granted(&self.ide, p, Instant::now()));
        match result {
            Ok(job) => {
                self.inline.ghost = Some(Ghost {
                    key,
                    job: Some(job),
                    raw: String::new(),
                    text: None,
                });
            }
            Err(err) if manual => {
                self.notify(Notice::Info(format!("No inline suggestion: {err}")));
            }
            Err(err) => log::debug!("inline suggestion not requested: {err}"),
        }
    }

    fn ghost_event(&mut self, event: AiEvent) {
        let limits = InlineLimits {
            max_lines: self.inline_settings().max_lines.clamp(1, 50),
            ..InlineLimits::default()
        };
        let Some(ghost) = &mut self.inline.ghost else {
            return;
        };
        match event {
            AiEvent::Chunk(text) => {
                // Bounded while streaming: a runaway answer is cut off.
                if ghost.raw.len() + text.len() > limits.max_bytes * 4 {
                    if let (Some(job), Some(service)) = (ghost.job, &mut self.ai_service) {
                        service.cancel(job);
                    }
                } else {
                    ghost.raw.push_str(&text);
                }
            }
            AiEvent::Finished => {
                ghost.job = None;
                ghost.text = clean_suggestion(&ghost.raw, limits);
                if ghost.text.is_none() {
                    self.inline.ghost = None;
                }
            }
            AiEvent::Cancelled | AiEvent::Failed(_) => {
                self.inline.ghost = None;
            }
            AiEvent::Usage(_) | AiEvent::ToolCall(_) | AiEvent::Stopped(_) => {}
        }
    }

    /// Insert the suggestion as one undoable change through the common
    /// transaction flow, checked against the revision it was made for.
    /// Nothing is saved.
    fn accept_ghost(&mut self) {
        let Some(ghost) = self.inline.ghost.take() else {
            return;
        };
        self.inline.due = None;
        let (Some(text), Some(doc)) = (ghost.text, self.active) else {
            return;
        };
        let model = self
            .inline_route()
            .map(|r| r.route.to_string())
            .unwrap_or_default();
        let proposal = EditProposal {
            title: "Accept inline suggestion".into(),
            source: ProposalSource::Ai(model),
            explanation: String::new(),
            evidence: Vec::new(),
            changes: vec![FileChange {
                target: ChangeTarget::Document {
                    id: doc,
                    revision: ide_core::text::Revision(ghost.key.revision),
                },
                edits: vec![
                    TextChange::chars(ghost.key.caret..ghost.key.caret, text.clone()).expecting(""),
                ],
            }],
        };
        match self.ide.apply_proposal(&proposal, &|_, _| true) {
            Ok(_) => {
                let caret = ghost.key.caret + text.chars().count();
                self.ide
                    .set_selection(doc, ide_core::text::Selection::caret(caret));
                self.views.entry(doc).or_default().scroll_to_caret = true;
            }
            Err(conflicts) => self.notify(Notice::Info(format!(
                "The suggestion no longer applies: {}",
                conflicts
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            ))),
        }
    }

    pub(super) fn offer_inline_opt_in(&mut self) {
        let Some(route) = self.inline_route() else {
            self.notify(Notice::Info(
                "Inline suggestions need an `inline` route in the [ai] settings.".into(),
            ));
            return;
        };
        if ide_ai::host::AiHost::ai_scope(&self.ide).is_none() {
            self.notify(Notice::Info("Open a folder first".into()));
            return;
        }
        self.dialog = Some(Dialog::AllowInline {
            destination: format!(
                "{} at {}, model {}",
                route.kind.label(),
                route.endpoint,
                route.route.model
            ),
            remote: !route.endpoint.is_loopback(),
        });
    }

    /// Record the folder's inline opt-in (until the app closes, at most
    /// [`INLINE_GRANT`]).
    pub(super) fn allow_inline(&mut self) {
        let (Some(route), Some(scope)) = (
            self.inline_route(),
            ide_ai::host::AiHost::ai_scope(&self.ide),
        ) else {
            return;
        };
        let root = scope.root.clone();
        let Some(service) = self.ai_service.as_mut() else {
            return;
        };
        match service.grant(
            scope,
            &route,
            Operation::AutomaticCompletion,
            PathScope::Under(root),
            Instant::now() + INLINE_GRANT,
        ) {
            Ok(_) => {
                if let Some(doc) = self.active {
                    // Back to typing where the user was.
                    self.views.entry(doc).or_default().request_focus = true;
                }
                self.notify(Notice::Info(format!(
                    "Inline suggestions allowed in this folder. Trigger one with {}.",
                    self.ide
                        .keymap()
                        .chord_for(ide_core::commands::ids::AI_INLINE_SUGGEST)
                        .map_or_else(
                            || "the AI: Inline Suggestion command".into(),
                            |c| c.to_string()
                        )
                )));
            }
            Err(err) => self.notify(Notice::Warning(err.to_string())),
        }
    }

    /// Stop inline suggestions: drop the opt-in and any suggestion.
    pub(super) fn stop_inline(&mut self) {
        self.drop_ghost();
        if let Some(service) = &mut self.ai_service {
            service.revoke_operation(Operation::AutomaticCompletion);
        }
        self.notify(Notice::Info(
            "Inline suggestions are off for this session".into(),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_split_prose_and_code() {
        let text = "Intro\n```rust\nfn a() {}\n```\nAfter\n```py\nopen";
        assert_eq!(
            split_blocks(text),
            vec![
                Block::Prose("Intro"),
                Block::Code {
                    tag: "rust",
                    code: "fn a() {}"
                },
                Block::Prose("After"),
                Block::Code {
                    tag: "py",
                    code: "open"
                },
            ]
        );
    }

    #[test]
    fn only_existing_workspace_files_become_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("p");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        std::fs::write(root.join(".env"), "").unwrap();
        std::fs::write(root.join("target/out.rs"), "").unwrap();
        std::fs::write(dir.path().join("secret.rs"), "").unwrap();
        let text = "See `src/main.rs:3` and src/main.rs, not ../secret.rs, /etc/passwd, \
                    .env, target/out.rs, src/missing.rs or https://evil.example/src/main.rs.";
        assert_eq!(
            workspace_links(text, &root),
            vec![
                ("src/main.rs".to_owned(), Some(3)),
                ("src/main.rs".to_owned(), None)
            ]
        );
    }
}
