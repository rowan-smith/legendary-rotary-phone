//! Application shell: layout, menus, tabs, dialogs and status bar.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Key, KeyboardShortcut, Modifiers, RichText};
use ide_ai::commands::AiCommand;
use ide_ai::service::{AiService, Prepared};
use ide_core::commands::ids;
use ide_core::config::ConfigPaths;
use ide_core::documents::{DiskState, DocumentId, ExternalVersion, SaveError, Severity};
use ide_core::extensions::ExtensionState;
use ide_core::keybindings::KeyChord;
use ide_core::languages::Capability;
use ide_core::languages::lsp::ServiceState;
use ide_core::metrics::{ProcessTreeMemory, process_tree_memory};
use ide_core::search::SearchLimits;
use ide_core::trust::{DecisionSource, Permission, Resolved};
use ide_core::{CommandOutcome, Ide, IdeEvent, IdeOptions, Notice, OpenRequest, SemanticStatus};

use crate::debug_ui::{self, DebugAction, DebugPanel, DebugTarget};
use crate::editor::{self, ViewState};
use crate::explorer::{self, ExplorerAction, ExplorerState};
use crate::tasks_ui::{
    self, DraftAction, TaskDraft, TasksAction, TasksPanel, TerminalAction, TerminalPanel,
};
use crate::workflows::{
    self, FindAction, FindBar, Picked, Picker, Review, ReviewAction, SearchAction, SearchPanel,
};
use crate::{Args, style};

const NOTICE_TTL: Duration = Duration::from_secs(8);
const MEMORY_REFRESH: Duration = Duration::from_secs(2);

enum ConflictAction {
    Overwrite(ExternalVersion),
    Compare,
    Reload,
    SaveAs,
}

/// Status-bar label and hover detail for execution trust.
fn trust_label(resolved: Option<Resolved>) -> (&'static str, String) {
    let Some(resolved) = resolved else {
        return ("restricted", String::new());
    };
    let label = if resolved.is_granted() {
        "trusted"
    } else {
        "restricted"
    };
    let detail = match resolved.source {
        DecisionSource::Explicit => format!("{label}: set for this folder"),
        DecisionSource::Inherited(from) => {
            format!("{label}: inherited from {}", from.display())
        }
        DecisionSource::Default => "restricted: folders are restricted until you trust them".into(),
        DecisionSource::Unavailable => {
            "restricted: trust settings could not be read, so everything is restricted".into()
        }
    };
    (label, detail)
}

/// One line describing how the disk version differs from the buffer.
fn compare_summary(disk: &str, mine: &str) -> String {
    if disk == mine {
        return "The contents are identical.".into();
    }
    let first = disk
        .lines()
        .zip(mine.lines())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| disk.lines().count().min(mine.lines().count()));
    format!(
        "First difference at line {}. On disk: {} lines, yours: {} lines.",
        first + 1,
        disk.lines().count(),
        mine.lines().count()
    )
}

enum Dialog {
    OpenFolder {
        input: String,
    },
    ConfirmClose(DocumentId),
    ConfirmExit,
    SaveConflict {
        id: DocumentId,
        external: Option<ExternalVersion>,
    },
    ConfirmReload(DocumentId),
    ConfirmTrust,
    Compare {
        id: DocumentId,
        disk: String,
        /// Buffer text captured when the dialog opened, not on every frame.
        mine: String,
    },
    SaveAs {
        id: DocumentId,
        input: String,
    },
    Palette(Picker),
    QuickOpen(Picker),
    GoToLine {
        input: String,
    },
    /// Name for a new file or folder in `dir`, or a new name for `path`.
    Name {
        kind: NameKind,
        path: PathBuf,
        input: String,
    },
    ConfirmDelete {
        path: PathBuf,
        unsaved: bool,
    },
    Recovery,
    Review(Box<Review>),
    /// New name for the symbol the language server prepared.
    RenameSymbol {
        input: String,
    },
    CodeActions(Picker),
    Definitions(Picker),
    AiPreview {
        prepared: Box<Prepared>,
        pending: Box<ai_ui::Pending>,
    },
    /// What to change in the selection (AI: Edit Selection).
    AiInstruction {
        input: String,
    },
    /// The per-folder opt-in for inline suggestions.
    AllowInline {
        destination: String,
        remote: bool,
    },
    /// The separate permission to share the paused debugger's state; the
    /// command that asked for it runs once allowed.
    AllowDebugger {
        destinations: Vec<String>,
        then: Option<ide_ai::commands::AiCommand>,
    },
    Extensions,
    RunTask(Picker),
    TaskEditor(Box<TaskDraft>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameKind {
    NewFile,
    NewFolder,
    Rename,
}

struct Perf {
    process_start: Instant,
    startup: bool,
    idle_memory: Option<u64>,
    typing: Option<usize>,
    typing_samples: Vec<(f64, Option<f32>, f64)>,
    frame_started: Option<Instant>,
    /// A benchmark keystroke was applied this frame.
    synthetic_input: bool,
    frames: u64,
    first_ui_done: Option<Duration>,
    reported: bool,
}

pub struct AxiomApp {
    ide: Ide,
    tabs: Vec<DocumentId>,
    active: Option<DocumentId>,
    views: HashMap<DocumentId, ViewState>,
    explorer: ExplorerState,
    notices: Vec<(Notice, Instant)>,
    dialog: Option<Dialog>,
    chat: ai_ui::ChatPanel,
    inline: ai_ui::InlineState,
    agent: agent_ui::AgentPanel,
    /// Built on first use from the global settings; never contacts a
    /// provider until the user sends a previewed request.
    ai_service: Option<AiService>,
    show_problems: bool,
    tasks: TasksPanel,
    debug: DebugPanel,
    terminal: TerminalPanel,
    find: FindBar,
    /// Match count for the find bar, recomputed only when it can change.
    find_count: Option<(
        ide_core::search::SearchQuery,
        DocumentId,
        u64,
        Result<usize, String>,
    )>,
    search: SearchPanel,
    applied_theme: String,
    was_focused: bool,
    memory: Option<(Instant, Option<ProcessTreeMemory>)>,
    allow_close: bool,
    perf: Perf,
}

impl AxiomApp {
    pub fn new(cc: &eframe::CreationContext<'_>, args: Args, process_start: Instant) -> Self {
        let ctx = cc.egui_ctx.clone();
        let config = args
            .config
            .clone()
            .map_or_else(ConfigPaths::discover, ConfigPaths::at);
        let mut options = IdeOptions::new(config);
        options.profile = args.profile.clone();
        options.waker = Box::new(move || ctx.request_repaint());
        #[cfg(test)]
        {
            options.server_overrides = args.language_servers.clone();
        }
        let ide = Ide::new(options);
        let mut app = Self {
            ide,
            tabs: Vec::new(),
            active: None,
            views: HashMap::new(),
            explorer: ExplorerState::default(),
            notices: Vec::new(),
            dialog: None,
            chat: ai_ui::ChatPanel::default(),
            inline: ai_ui::InlineState::default(),
            agent: agent_ui::AgentPanel::default(),
            ai_service: None,
            show_problems: false,
            tasks: TasksPanel::default(),
            debug: DebugPanel::default(),
            terminal: TerminalPanel::default(),
            find: FindBar::default(),
            find_count: None,
            search: SearchPanel::default(),
            applied_theme: String::new(),
            was_focused: true,
            memory: None,
            allow_close: false,
            perf: Perf {
                process_start,
                startup: args.perf_startup,
                idle_memory: args.perf_idle_memory,
                typing: args.perf_typing,
                typing_samples: Vec::new(),
                frame_started: None,
                synthetic_input: false,
                frames: 0,
                first_ui_done: None,
                reported: false,
            },
        };
        if let Some(path) = args.path {
            app.open_path(&path);
        }
        app
    }

    fn notify(&mut self, notice: Notice) {
        match &notice {
            Notice::Error(t) => log::error!("{t}"),
            Notice::Warning(t) => log::warn!("{t}"),
            Notice::Info(t) => log::info!("{t}"),
        }
        self.notices.push((notice, Instant::now()));
        if self.notices.len() > 6 {
            self.notices.remove(0);
        }
    }

    /// Open a folder, or a file together with its parent folder.
    fn open_path(&mut self, path: &Path) {
        let (folder, file) = if path.is_file() {
            (self.ide.project_root_for(path), Some(path.to_path_buf()))
        } else {
            (path.to_path_buf(), None)
        };
        match self.ide.open_workspace(&folder) {
            Ok(()) => {
                self.tabs.clear();
                self.active = None;
                self.views.clear();
                self.explorer = ExplorerState::default();
                if let Some(file) = file {
                    self.open_file(&file);
                }
                if !self.ide.recoverable().is_empty() {
                    self.dialog = Some(Dialog::Recovery);
                }
            }
            Err(err) => self.notify(Notice::Error(err.to_string())),
        }
    }

    /// Open without blocking the frame: the file is read in the background
    /// and shown when `poll` reports it.
    fn open_file(&mut self, path: &Path) {
        match self.ide.open_file_async(path) {
            Ok(OpenRequest::Existing(id)) => self.show_document(id),
            Ok(OpenRequest::Started) => {}
            Err(err) => self.notify(Notice::Error(err.to_string())),
        }
    }

    /// Ctrl+S: write in the background; typing continues meanwhile.
    fn save_in_background(&mut self, id: DocumentId) {
        if self.ide.document(id).is_some_and(|d| d.untitled) {
            self.open_save_as(id);
            return;
        }
        if let Err(err) = self.ide.save_async(id) {
            self.notify(Notice::Error(err.to_string()));
        }
    }

    fn show_document(&mut self, id: DocumentId) {
        if !self.tabs.contains(&id) {
            self.tabs.push(id);
        }
        self.active = Some(id);
        self.views.entry(id).or_default().scroll_to_caret = true;
    }

    fn close_document(&mut self, id: DocumentId, force: bool) {
        match self.ide.close_document(id, force) {
            Ok(()) => {
                let index = self.tabs.iter().position(|t| *t == id);
                self.tabs.retain(|t| *t != id);
                self.views.remove(&id);
                if self.active == Some(id) {
                    self.active = index.and_then(|i| {
                        self.tabs
                            .get(i.min(self.tabs.len().saturating_sub(1)))
                            .copied()
                    });
                }
            }
            Err(_) => self.dialog = Some(Dialog::ConfirmClose(id)),
        }
    }

    fn save(&mut self, id: DocumentId) -> bool {
        match self.ide.save(id) {
            Ok(()) => true,
            Err(SaveError::Conflict { external, .. }) => {
                self.dialog = Some(Dialog::SaveConflict { id, external });
                false
            }
            Err(err) => {
                self.notify(Notice::Error(err.to_string()));
                false
            }
        }
    }

    fn open_compare(&mut self, id: DocumentId) {
        match self.ide.disk_text(id) {
            Ok(disk) => {
                let mine = self
                    .ide
                    .document(id)
                    .map(|d| d.text.text())
                    .unwrap_or_default();
                self.dialog = Some(Dialog::Compare { id, disk, mine });
            }
            Err(err) => self.notify(Notice::Error(err.to_string())),
        }
    }

    fn open_save_as(&mut self, id: DocumentId) {
        let input = self
            .ide
            .document(id)
            .map(|d| {
                if d.untitled {
                    // Suggest the open folder for a new file.
                    self.ide
                        .workspace()
                        .map(|w| w.root().join(d.file_name()).display().to_string())
                        .unwrap_or_default()
                } else {
                    d.path.display().to_string()
                }
            })
            .unwrap_or_default();
        self.dialog = Some(Dialog::SaveAs { id, input });
    }

    fn ask_name(&mut self, kind: NameKind, path: PathBuf) {
        let input = match kind {
            NameKind::Rename => path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            NameKind::NewFile | NameKind::NewFolder => String::new(),
        };
        self.dialog = Some(Dialog::Name { kind, path, input });
    }

    fn ask_delete(&mut self, path: PathBuf) {
        let unsaved = self
            .ide
            .documents()
            .any(|d| d.path.starts_with(&path) && d.is_dirty());
        self.dialog = Some(Dialog::ConfirmDelete { path, unsaved });
    }

    /// Workspace-relative paths a proposal changes (for the agent).
    fn proposal_files(&self, proposal: &ide_core::transaction::EditProposal) -> Vec<String> {
        use ide_core::transaction::ChangeTarget;
        let root = self.ide.workspace().map(|w| w.root().to_path_buf());
        proposal
            .changes
            .iter()
            .filter_map(|change| {
                let path = match &change.target {
                    ChangeTarget::Document { id, .. } => self.ide.document(*id)?.path.clone(),
                    ChangeTarget::File { path, .. } | ChangeTarget::NewFile { path } => {
                        path.clone()
                    }
                };
                let relative = path.strip_prefix(root.as_deref()?).ok()?;
                Some(
                    relative
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/"),
                )
            })
            .collect()
    }

    /// Show a proposal for review, or say why it cannot apply.
    fn review(&mut self, proposal: ide_core::transaction::EditProposal) {
        match self.ide.preview_proposal(&proposal) {
            Ok(preview) if preview.is_empty() => {
                self.notify(Notice::Info("Nothing to change".into()));
            }
            Ok(preview) => {
                self.dialog = Some(Dialog::Review(Box::new(Review::new(proposal, preview))));
            }
            Err(conflicts) => self.notify(Notice::Warning(format!(
                "The change cannot be applied: {}",
                conflicts
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            ))),
        }
    }

    fn find_action(&mut self, action: FindAction) {
        let Some(doc) = self.active else { return };
        let query = self.find.fields.query();
        let replacement = self.find.fields.replacement.clone();
        let result = match action {
            FindAction::Next => self.ide.find_next(doc, &query, false).map(|_| ()),
            FindAction::Previous => self.ide.find_next(doc, &query, true).map(|_| ()),
            FindAction::Replace => self.ide.replace_next(doc, &query, &replacement).map(|_| ()),
            FindAction::ReplaceAll => self
                .ide
                .replace_all(doc, &query, &replacement)
                .map(|n| self.notify(Notice::Info(format!("Replaced {n}")))),
            FindAction::Close => {
                self.find.open = false;
                Ok(())
            }
        };
        match result {
            Ok(()) => {
                self.views.entry(doc).or_default().scroll_to_caret = true;
            }
            Err(err) => self.notify(Notice::Warning(err)),
        }
    }

    fn search_panel(&mut self, ui: &mut egui::Ui) {
        let Some(root) = self.ide.workspace().map(|w| w.root().to_path_buf()) else {
            return;
        };
        let state = self.ide.search_state().clone();
        let Some(action) = workflows::search_panel(ui, &mut self.search, &state, &root) else {
            return;
        };
        match action {
            SearchAction::Run => {
                let query = self.search.fields.query();
                if let Err(err) = self.ide.search_workspace(&query, SearchLimits::default()) {
                    self.notify(Notice::Warning(err));
                }
            }
            SearchAction::Cancel => self.ide.cancel_search(),
            SearchAction::Open { path, line, column } => match self.ide.open_file(&path) {
                Ok(doc) => {
                    self.show_document(doc);
                    self.ide.go_to_line(doc, line, Some(column));
                }
                Err(err) => self.notify(Notice::Error(err.to_string())),
            },
            SearchAction::ReplaceAll => {
                let query = self.search.fields.query();
                match self
                    .ide
                    .proposal_from_search(&query, &self.search.fields.replacement)
                {
                    Ok(proposal) => self.review(proposal),
                    Err(err) => self.notify(Notice::Warning(err)),
                }
            }
            SearchAction::Close => {
                self.ide.cancel_search();
                self.search.open = false;
            }
        }
    }

    fn run_command(&mut self, id: &str, ctx: &egui::Context) {
        match id {
            ids::OPEN_FOLDER => {
                let input = self
                    .ide
                    .workspace()
                    .map(|w| w.root().display().to_string())
                    .unwrap_or_default();
                self.dialog = Some(Dialog::OpenFolder { input });
            }
            ids::SAVE => {
                if let Some(doc) = self.active {
                    self.save_in_background(doc);
                }
            }
            ids::SAVE_AS => {
                if let Some(doc) = self.active {
                    self.open_save_as(doc);
                }
            }
            ids::CLOSE => {
                if let Some(doc) = self.active {
                    self.close_document(doc, false);
                }
            }
            ids::COMMAND_PALETTE => self.dialog = Some(Dialog::Palette(Picker::default())),
            ids::NEW_FILE => {
                let id = self.ide.new_untitled();
                self.show_document(id);
            }
            ids::RENAME_FILE | ids::DELETE_FILE => {
                let Some(path) = self
                    .active
                    .and_then(|d| self.ide.document(d))
                    .filter(|d| !d.untitled)
                    .map(|d| d.path.clone())
                else {
                    self.notify(Notice::Info("Open a saved file first".into()));
                    return;
                };
                if id == ids::RENAME_FILE {
                    self.ask_name(NameKind::Rename, path);
                } else {
                    self.ask_delete(path);
                }
            }
            ids::RECOVER => {
                if self.ide.recoverable().is_empty() {
                    self.notify(Notice::Info(
                        "There are no unsaved changes to recover".into(),
                    ));
                } else {
                    self.dialog = Some(Dialog::Recovery);
                }
            }
            ids::FIND | ids::REPLACE => {
                if self.active.is_some() {
                    self.find.open = true;
                    self.find.replace = id == ids::REPLACE;
                    self.find.focus = true;
                    if let Some(text) = self.active.and_then(|d| self.ide.selected_text(d))
                        && !text.contains('\n')
                    {
                        self.find.fields.pattern = text;
                    }
                }
            }
            ids::FIND_IN_FILES => {
                if self.ide.workspace().is_some() {
                    self.search.open = true;
                    self.search.focus = true;
                }
            }
            ids::QUICK_OPEN => {
                if self.ide.workspace().is_some() {
                    if let Err(err) = self.ide.request_file_list() {
                        self.notify(Notice::Error(err.to_string()));
                    }
                    self.dialog = Some(Dialog::QuickOpen(Picker::default()));
                }
            }
            ids::GO_TO_LINE => {
                if self.active.is_some() {
                    self.dialog = Some(Dialog::GoToLine {
                        input: String::new(),
                    });
                }
            }
            ids::UNDO_TRANSACTION => match self
                .ide
                .transactions()
                .last()
                .map(|t| (t.id, t.title.clone()))
            {
                Some((tx, title)) => match self.ide.undo_transaction(tx) {
                    Ok(()) => self.notify(Notice::Info(format!("Undid “{title}”"))),
                    Err(conflicts) => self.notify(Notice::Warning(format!(
                        "Cannot undo “{title}”: {}",
                        conflicts
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join("; ")
                    ))),
                },
                None => self.notify(Notice::Info("No multi-file change to undo".into())),
            },
            ids::NEXT_TAB | ids::PREVIOUS_TAB => self.cycle_tab(id == ids::NEXT_TAB),
            ids::TOGGLE_PROBLEMS => self.show_problems = !self.show_problems,
            ids::TOGGLE_TASKS => {
                self.tasks.open = !self.tasks.open;
                if self.tasks.open {
                    self.discover_tasks();
                }
            }
            ids::RUN_TASK => {
                self.discover_tasks();
                if self.ide.task_configs().is_empty() {
                    self.tasks.open = true;
                    self.notify(Notice::Info(
                        "No tasks yet; add a command in the Tasks panel".into(),
                    ));
                } else {
                    self.dialog = Some(Dialog::RunTask(Picker::default()));
                }
            }
            ids::BUILD_TASK | ids::TEST_TASK => {
                self.discover_tasks();
                let action = if id == ids::BUILD_TASK {
                    ide_core::languages::provider::TaskAction::Build
                } else {
                    ide_core::languages::provider::TaskAction::Test
                };
                let file = self
                    .active
                    .and_then(|d| self.ide.document(d))
                    .map(|d| d.path.clone());
                match self.ide.run_task_action_for(action, file.as_deref()) {
                    Ok(run) => self.show_run(run),
                    Err(err) => self.notify(Notice::Warning(err)),
                }
            }
            ids::CONFIGURE_TASKS => {
                self.discover_tasks();
                self.tasks.open = true;
                let draft = self
                    .tasks
                    .selected
                    .as_ref()
                    .and_then(|t| self.ide.task_config(t))
                    .map_or_else(TaskDraft::new_custom, TaskDraft::from_config);
                self.dialog = Some(Dialog::TaskEditor(Box::new(draft)));
            }
            ids::NEW_TERMINAL => self.new_terminal(),
            ids::TOGGLE_DEBUG => {
                self.debug.open = !self.debug.open;
                if self.debug.open {
                    self.discover_tasks();
                }
            }
            ids::DEBUG_START => {
                let live = self
                    .ide
                    .debug_session()
                    .is_some_and(|s| s.state().is_live());
                if live {
                    self.debug_action(DebugAction::Continue);
                } else {
                    self.debug.open = true;
                    self.discover_tasks();
                    let targets = self.debug_targets();
                    let target = self
                        .debug
                        .target
                        .clone()
                        .filter(|t| targets.contains(t))
                        .or_else(|| targets.first().cloned());
                    match target {
                        Some(target) => self.debug_action(DebugAction::Start(target)),
                        None => self.notify(Notice::Info(
                            "Nothing to debug yet: build a project or open a Python file".into(),
                        )),
                    }
                }
            }
            ids::DEBUG_STOP => self.debug_action(DebugAction::Stop),
            ids::DEBUG_PAUSE => self.debug_action(DebugAction::Pause),
            ids::DEBUG_STEP_OVER => self.debug_action(DebugAction::StepOver),
            ids::DEBUG_STEP_INTO => self.debug_action(DebugAction::StepIn),
            ids::DEBUG_STEP_OUT => self.debug_action(DebugAction::StepOut),
            ids::TOGGLE_BREAKPOINT => {
                if let Some(doc) = self.active
                    && let Some((line, _)) = self.ide.caret_display(doc)
                    && let Some(path) = self.ide.document(doc).map(|d| d.path.clone())
                    && let Err(err) = self.ide.toggle_breakpoint(&path, line as u32)
                {
                    self.notify(Notice::Warning(err));
                }
            }
            ids::FOCUS_EDITOR => {
                if let Some(doc) = self.active {
                    self.views.entry(doc).or_default().request_focus = true;
                }
            }
            ids::TRUST_WORKSPACE => {
                if self.ide.workspace().is_some() {
                    self.dialog = Some(Dialog::ConfirmTrust);
                }
            }
            ids::EXPLAIN_SELECTION => self.ai_command(AiCommand::ExplainSelection, ctx),
            ids::AI_EXPLAIN_SYMBOL => self.ai_command(AiCommand::ExplainSymbol, ctx),
            ids::AI_EXPLAIN_DIAGNOSTIC => self.ai_command(AiCommand::ExplainDiagnostic, ctx),
            ids::AI_SUGGEST_FIX => self.ai_command(AiCommand::SuggestFix, ctx),
            ids::AI_GENERATE_TESTS => self.ai_command(AiCommand::GenerateTests, ctx),
            ids::AI_REVIEW_CHANGES => self.ai_command(AiCommand::ReviewChanges, ctx),
            ids::AI_EXPLAIN_BUILD_FAILURE => self.ai_command(AiCommand::ExplainBuildFailure, ctx),
            ids::AI_EXPLAIN_TEST_FAILURE => self.ai_command(AiCommand::ExplainTestFailure, ctx),
            ids::AI_EXPLAIN_DEBUGGER => self.debugger_command(AiCommand::ExplainDebuggerState, ctx),
            ids::AI_EXPLAIN_PREDICTION => self.debugger_command(AiCommand::ExplainPrediction, ctx),
            ids::AI_DEBUG_FIX => self.debugger_command(AiCommand::DebugFix, ctx),
            ids::AI_ALLOW_DEBUGGER => self.offer_debugger_sharing(None, ctx),
            ids::AI_STOP_DEBUGGER => self.stop_debugger_sharing(),
            ids::AI_AGENT => self.toggle_agent(),
            ids::AI_CHAT => self.toggle_chat(),
            ids::AI_EDIT_SELECTION => {
                self.dialog = Some(Dialog::AiInstruction {
                    input: String::new(),
                });
            }
            ids::AI_INLINE_SUGGEST => {
                if let Err(message) = self.ensure_ai_service(ctx) {
                    self.notify(Notice::Info(format!("AI is not set up. {message}")));
                } else {
                    self.request_inline(true);
                }
            }
            ids::AI_ALLOW_INLINE => {
                if let Err(message) = self.ensure_ai_service(ctx) {
                    self.notify(Notice::Info(format!("AI is not set up. {message}")));
                } else {
                    self.offer_inline_opt_in();
                }
            }
            ids::AI_STOP_INLINE => self.stop_inline(),
            ids::MANAGE_EXTENSIONS => self.dialog = Some(Dialog::Extensions),
            _ => match self.ide.execute_command(id, self.active) {
                Ok(CommandOutcome::Done) => {
                    if let Some(doc) = self.active {
                        self.views.entry(doc).or_default().scroll_to_caret = true;
                    }
                }
                Ok(CommandOutcome::NotHandledByCore) => {
                    self.notify(Notice::Warning(format!(
                        "command `{id}` is not available here"
                    )));
                }
                Err(message) => self.notify(Notice::Error(message)),
            },
        }
        ctx.request_repaint();
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() {
            return; // dialogs own the keyboard
        }
        // Most modifiers first, so Ctrl+Shift+S is not taken by Ctrl+S.
        let bindings: Vec<(String, KeyboardShortcut)> = self
            .ide
            .keymap()
            .bindings()
            .into_iter()
            .filter_map(|(command, chord)| Some((command.to_owned(), to_shortcut(chord)?)))
            .collect();
        for (command, shortcut) in bindings {
            // A focused terminal gets plain Ctrl+letter (Ctrl+C, Ctrl+R, …).
            if self.terminal.focused
                && shortcut.modifiers == Modifiers::COMMAND
                && shortcut.logical_key.name().len() == 1
            {
                continue;
            }
            if ctx.input_mut(|i| i.consume_shortcut(&shortcut)) {
                self.run_command(&command, ctx);
            }
        }
    }

    fn cycle_tab(&mut self, forward: bool) {
        let Some(active) = self.active else { return };
        let Some(index) = self.tabs.iter().position(|t| *t == active) else {
            return;
        };
        let len = self.tabs.len();
        let next = if forward {
            (index + 1) % len
        } else {
            (index + len - 1) % len
        };
        self.active = Some(self.tabs[next]);
    }

    fn process_events(&mut self, ctx: &egui::Context) {
        for event in self.ide.poll(Instant::now()) {
            match event {
                IdeEvent::Notice(notice) => self.notify(notice),
                IdeEvent::Navigate(doc) => self.show_document(doc),
                IdeEvent::Saved(_) | IdeEvent::Changed => {}
                IdeEvent::Review(proposal) => self.review(*proposal),
                IdeEvent::SaveFailed {
                    id,
                    error: SaveError::Conflict { external, .. },
                } => self.dialog = Some(Dialog::SaveConflict { id, external }),
                IdeEvent::SaveFailed { error, .. } => self.notify(Notice::Error(error.to_string())),
            }
        }
        // Language-service timers (idle eviction, restarts) without polling loops.
        if let Some(deadline) = self.ide.next_wakeup() {
            ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
        }
        // AI events. The service re-checks the workspace, permission epoch
        // and sharing permission first, and cancels work that lost them.
        self.process_ai_events(ctx);
        // External changes are checked when the window regains focus (no polling).
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        if focused && !self.was_focused {
            // Probed on background threads; outcomes arrive through `poll`.
            self.ide.check_external_changes_async();
        }
        self.was_focused = focused;
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_close
            && self.ide.has_unsaved_documents()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.dialog = Some(Dialog::ConfirmExit);
        }
    }

    // ---- panels -----------------------------------------------------------------

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let mut command: Option<String> = None;
        // Titles and effective shortcuts come from the command registry,
        // so remapped keys show up here.
        let labels: HashMap<String, String> = self
            .ide
            .commands()
            .iter()
            .map(|c| {
                let label = match &c.shortcut {
                    Some(s) => format!("{}   {s}", c.title),
                    None => c.title.clone(),
                };
                (c.id.clone(), label)
            })
            .collect();
        egui::MenuBar::new().ui(ui, |ui| {
            let mut item = |ui: &mut egui::Ui, id: &str, _: &str| {
                let label = labels.get(id).map_or(id, String::as_str);
                if ui.button(label).clicked() {
                    command = Some(id.to_owned());
                    ui.close();
                }
            };
            ui.menu_button("File", |ui| {
                item(ui, ids::NEW_FILE, "");
                item(ui, ids::OPEN_FOLDER, "");
                ui.separator();
                item(ui, ids::SAVE, "");
                item(ui, ids::SAVE_AS, "");
                item(ui, ids::SAVE_ALL, "");
                ui.separator();
                item(ui, ids::RENAME_FILE, "");
                item(ui, ids::DELETE_FILE, "");
                item(ui, ids::RECOVER, "");
                ui.separator();
                item(ui, ids::CLOSE, "");
            });
            ui.menu_button("Edit", |ui| {
                item(ui, ids::UNDO, "");
                item(ui, ids::REDO, "");
                item(ui, ids::UNDO_TRANSACTION, "");
                ui.separator();
                item(ui, ids::FIND, "");
                item(ui, ids::REPLACE, "");
                item(ui, ids::FIND_IN_FILES, "");
                ui.separator();
                item(ui, ids::SELECT_ALL, "");
            });
            ui.menu_button("Go", |ui| {
                item(ui, ids::QUICK_OPEN, "");
                item(ui, ids::GO_TO_LINE, "");
                item(ui, ids::GOTO_DEFINITION, "");
                item(ui, ids::FIND_REFERENCES, "");
                item(ui, ids::NEXT_TAB, "");
                item(ui, ids::PREVIOUS_TAB, "");
            });
            ui.menu_button("View", |ui| {
                item(ui, ids::COMMAND_PALETTE, "");
                item(ui, ids::TOGGLE_PROBLEMS, "");
                item(ui, ids::TOGGLE_THEME, "");
                ui.menu_button("Theme", |ui| {
                    let current = self.ide.theme().id.clone();
                    let themes: Vec<_> = self
                        .ide
                        .themes()
                        .iter()
                        .map(|t| (t.id.clone(), t.label.clone()))
                        .collect();
                    for (id, label) in themes {
                        if ui.radio(current == id, label).clicked() {
                            if let Err(err) = self.ide.set_theme(&id) {
                                self.notices.push((Notice::Error(err), Instant::now()));
                            }
                            ui.close();
                        }
                    }
                });
                item(ui, ids::MANAGE_EXTENSIONS, "");
                if let Some(ai) = self.ide.settings().ai.as_ref() {
                    let mut enabled = ai.enabled;
                    if ui.checkbox(&mut enabled, "AI Enabled").changed() {
                        self.set_ai_enabled(enabled);
                    }
                }
            });
            ui.menu_button("Workspace", |ui| {
                item(ui, ids::TRUST_WORKSPACE, "");
                item(ui, ids::RESTRICT_WORKSPACE, "");
                item(ui, ids::ALLOW_SHARING, "");
                item(ui, ids::DENY_SHARING, "");
                item(ui, ids::RESTART_SERVERS, "");
                if ui.button("Refresh Explorer").clicked() {
                    if let Err(err) = self.ide.refresh_tree() {
                        self.notices
                            .push((Notice::Error(err.to_string()), Instant::now()));
                    }
                    ui.close();
                }
            });
            ui.menu_button("Run", |ui| {
                item(ui, ids::RUN_TASK, "");
                item(ui, ids::BUILD_TASK, "");
                item(ui, ids::TEST_TASK, "");
                item(ui, ids::CONFIGURE_TASKS, "");
                item(ui, ids::TOGGLE_TASKS, "");
                ui.separator();
                item(ui, ids::DEBUG_START, "");
                item(ui, ids::DEBUG_PAUSE, "");
                item(ui, ids::DEBUG_STEP_OVER, "");
                item(ui, ids::DEBUG_STEP_INTO, "");
                item(ui, ids::DEBUG_STEP_OUT, "");
                item(ui, ids::DEBUG_STOP, "");
                item(ui, ids::TOGGLE_BREAKPOINT, "");
                item(ui, ids::TOGGLE_DEBUG, "");
                ui.separator();
                item(ui, ids::NEW_TERMINAL, "");
            });
            ui.menu_button("Code", |ui| {
                item(ui, ids::TRIGGER_SUGGEST, "");
                item(ui, ids::SIGNATURE_HELP, "");
                item(ui, ids::SHOW_HOVER, "");
                ui.separator();
                item(ui, ids::GOTO_DEFINITION, "");
                item(ui, ids::FIND_REFERENCES, "");
                item(ui, ids::RENAME_SYMBOL, "");
                item(ui, ids::QUICK_FIX, "");
                item(ui, ids::FORMAT_DOCUMENT, "");
            });
            ui.menu_button("AI", |ui| {
                item(ui, ids::AI_CHAT, "");
                item(ui, ids::AI_EDIT_SELECTION, "");
                item(ui, ids::AI_INLINE_SUGGEST, "");
                item(ui, ids::AI_ALLOW_INLINE, "");
                item(ui, ids::AI_STOP_INLINE, "");
                ui.separator();
                item(ui, ids::EXPLAIN_SELECTION, "");
                item(ui, ids::AI_EXPLAIN_SYMBOL, "");
                item(ui, ids::AI_EXPLAIN_DIAGNOSTIC, "");
                item(ui, ids::AI_SUGGEST_FIX, "");
                item(ui, ids::AI_GENERATE_TESTS, "");
                item(ui, ids::AI_REVIEW_CHANGES, "");
                item(ui, ids::AI_EXPLAIN_BUILD_FAILURE, "");
                item(ui, ids::AI_EXPLAIN_TEST_FAILURE, "");
                ui.separator();
                item(ui, ids::AI_EXPLAIN_DEBUGGER, "");
                item(ui, ids::AI_EXPLAIN_PREDICTION, "");
                item(ui, ids::AI_DEBUG_FIX, "");
                item(ui, ids::AI_ALLOW_DEBUGGER, "");
                item(ui, ids::AI_STOP_DEBUGGER, "");
                ui.separator();
                item(ui, ids::AI_AGENT, "");
            });
        });
        if let Some(id) = command {
            self.run_command(&id, &ui.ctx().clone());
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            match self.ide.workspace() {
                Some(ws) => {
                    let name = ws.name().to_owned();
                    let (label, detail) = trust_label(
                        self.ide
                            .workspace_permission(Permission::WorkspaceExecution),
                    );
                    let sharing_off = self
                        .ide
                        .workspace_permission(Permission::ExternalSharing)
                        .is_some_and(|r| !r.is_granted());
                    let sharing = if sharing_off { ", AI sharing off" } else { "" };
                    ui.label(format!("{name} ({label}{sharing})"))
                        .on_hover_text(detail);
                }
                None => {
                    ui.label("No folder open");
                }
            }
            ui.separator();
            ui.label(format!("Profile: {}", self.ide.profile().name));
            if let Some(id) = self.active
                && let Some(doc) = self.ide.document(id)
            {
                ui.separator();
                if let Some((line, column)) = self.ide.caret_display(id) {
                    ui.label(format!("Ln {line}, Col {column}"));
                }
                ui.separator();
                let status = self.ide.language_status(id);
                ui.label(&status.language);
                ui.separator();
                // Syntax and semantic providers are shown separately.
                let syntax = match status.grammar {
                    Some(grammar) => format!("Syntax: Tree-sitter ({})", grammar.name()),
                    None if status.syntax_too_large => "Syntax: off (file over 1 MiB)".into(),
                    None => "Syntax: none".into(),
                };
                ui.label(syntax);
                ui.separator();
                let mut details = String::from(
                    "Semantic features come from a language server and need a trusted folder.",
                );
                let semantic = match &status.semantic {
                    SemanticStatus::NoServer => "Semantic: none".to_owned(),
                    SemanticStatus::DisabledByProfile { server } => {
                        format!("Semantic: {server} off (profile)")
                    }
                    SemanticStatus::RestrictedWorkspace { server } => {
                        format!("Semantic: {server} off (restricted)")
                    }
                    SemanticStatus::OutsideWorkspace => "Semantic: off (outside folder)".to_owned(),
                    SemanticStatus::Service {
                        server,
                        state,
                        capabilities,
                    } => {
                        let caps: Vec<_> = capabilities.iter().map(Capability::label).collect();
                        if !caps.is_empty() {
                            details = format!("{server} provides: {}", caps.join(", "));
                        }
                        if let ServiceState::Crashed { message }
                        | ServiceState::Failed { message } = state
                        {
                            details = message.clone();
                        }
                        format!("Semantic: {server} {}", state.label())
                    }
                };
                ui.label(semantic).on_hover_text(details);
                ui.separator();
                let errors = doc
                    .diagnostics
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .count();
                let warnings = doc.diagnostics.len() - errors;
                if ui
                    .link(format!("{errors} errors, {warnings} warnings"))
                    .on_hover_text("Diagnostics from the language server (Ctrl+Shift+M)")
                    .clicked()
                {
                    self.show_problems = !self.show_problems;
                }
                ui.separator();
                let encoding = if doc.text.encoding().bom {
                    "UTF-8 BOM"
                } else {
                    "UTF-8"
                };
                ui.label(format!("{encoding} · {}", doc.text.line_ending().label()));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let stale = self
                    .memory
                    .as_ref()
                    .is_none_or(|(at, _)| at.elapsed() > MEMORY_REFRESH);
                if stale {
                    self.memory = Some((Instant::now(), process_tree_memory(std::process::id())));
                }
                if let Some((_, Some(tree))) = &self.memory {
                    let mib = |kib: u64| kib as f64 / 1024.0;
                    let (label, total) = match tree.total_pss_kib() {
                        Some(pss) => ("PSS", pss),
                        None => ("RSS", tree.total_rss_kib()),
                    };
                    ui.label(format!(
                        "{label} {:.0} MiB · {} proc",
                        mib(total),
                        tree.processes.len()
                    ))
                    .on_hover_text("Memory of the IDE and all child processes (language servers)");
                }
            });
        });
    }

    fn problems_panel(&mut self, ui: &mut egui::Ui) {
        let files = self.ide.problems();
        let count = |severity: Severity| {
            files
                .iter()
                .flat_map(|f| &f.problems)
                .filter(|p| p.severity == severity)
                .count()
        };
        let mut jump = None;
        ui.horizontal(|ui| {
            ui.strong("Problems");
            ui.weak(format!(
                "{} errors, {} warnings, {} other",
                count(Severity::Error),
                count(Severity::Warning),
                count(Severity::Information) + count(Severity::Hint)
            ));
            if self.ide.problems_dropped() > 0 {
                ui.weak(format!(
                    "({} more files not shown)",
                    self.ide.problems_dropped()
                ));
            }
            if ui.small_button("×").clicked() {
                self.show_problems = false;
            }
        });
        let root = self.ide.workspace().map(|w| w.root().to_path_buf());
        egui::ScrollArea::vertical()
            .id_salt("problems")
            .show(ui, |ui| {
                if files.is_empty() {
                    ui.weak("No problems reported by language servers.");
                }
                for file in &files {
                    let shown = root
                        .as_ref()
                        .and_then(|r| file.path.strip_prefix(r).ok())
                        .unwrap_or(&file.path)
                        .display()
                        .to_string();
                    egui::CollapsingHeader::new(format!("{shown} ({})", file.problems.len()))
                        .id_salt(("problems-file", &file.path))
                        .default_open(true)
                        .show(ui, |ui| {
                            for problem in &file.problems {
                                let icon = match problem.severity {
                                    Severity::Error => "error",
                                    Severity::Warning => "warning",
                                    Severity::Information => "info",
                                    Severity::Hint => "hint",
                                };
                                let text = format!(
                                    "{icon} {}:{}  {}",
                                    problem.position.line + 1,
                                    problem.position.character + 1,
                                    problem.message.lines().next().unwrap_or_default()
                                );
                                if ui.selectable_label(false, text).clicked() {
                                    jump = Some((file.path.clone(), problem.position));
                                }
                            }
                        });
                }
            });
        if let Some((path, position)) = jump {
            let events = self.ide.open_problem(&path, position);
            self.handle_ide_events(events);
        }
    }

    /// Events returned directly by a core call (outside `poll`).
    /// Ask providers for projects (and so tasks) if not done yet.
    fn discover_tasks(&mut self) {
        if let Err(err) = self.ide.request_projects() {
            log::debug!("project discovery deferred: {err}");
        }
    }

    fn show_run(&mut self, run: ide_core::tasks::RunId) {
        self.tasks.open = true;
        self.tasks.run = Some(run);
        self.tasks.tab = tasks_ui::TaskTab::Output;
    }

    fn run_task(&mut self, task: &ide_core::tasks::TaskId) {
        match self.ide.run_task(task) {
            Ok(run) => self.show_run(run),
            Err(err) => self.notify(Notice::Warning(err)),
        }
    }

    fn tasks_panel(&mut self, ui: &mut egui::Ui) {
        for action in tasks_ui::tasks_panel(ui, &self.ide, &mut self.tasks) {
            match action {
                TasksAction::Run(task) => self.run_task(&task),
                TasksAction::Cancel(run) => self.ide.cancel_task(run),
                TasksAction::Configure(task) => {
                    let draft = task
                        .and_then(|t| self.ide.task_config(&t).map(TaskDraft::from_config))
                        .unwrap_or_else(TaskDraft::new_custom);
                    self.dialog = Some(Dialog::TaskEditor(Box::new(draft)));
                }
                TasksAction::NewCustom => {
                    self.dialog = Some(Dialog::TaskEditor(Box::new(TaskDraft::new_custom())));
                }
                TasksAction::OpenProblem(run, i) => {
                    let events = self.ide.open_task_problem(run, i);
                    self.handle_ide_events(events);
                }
                TasksAction::OpenTest(run, i) => {
                    let events = self.ide.open_task_test(run, i);
                    self.handle_ide_events(events);
                }
                TasksAction::SelectToolchain(project, path) => {
                    if let Err(err) = self.ide.select_toolchain(&project, path.as_deref()) {
                        self.notify(Notice::Warning(err));
                    }
                    self.tasks.refresh_toolchain();
                }
                TasksAction::Close => self.tasks.open = false,
            }
        }
    }

    fn debug_targets(&self) -> Vec<DebugTarget> {
        let active = self
            .active
            .and_then(|d| self.ide.document(d))
            .map(|d| d.path.clone());
        debug_ui::targets(&self.ide, active)
    }

    fn debug_panel(&mut self, ui: &mut egui::Ui) {
        let targets = self.debug_targets();
        for action in debug_ui::debug_panel(ui, &self.ide, &mut self.debug, &targets) {
            self.debug_action(action);
        }
    }

    fn debug_action(&mut self, action: DebugAction) {
        let result = match action {
            DebugAction::Start(target) => {
                self.debug.target = Some(target.clone());
                match target {
                    DebugTarget::Program { project, path } => {
                        self.ide.debug_program(&project, &path).map(|_| ())
                    }
                    DebugTarget::Artifact { run, target } => {
                        self.ide.debug_artifact(run, &target).map(|_| ())
                    }
                }
            }
            DebugAction::Continue => self.ide.debug_continue(),
            DebugAction::Pause => self.ide.debug_pause(),
            DebugAction::StepOver => self.ide.debug_step_over(),
            DebugAction::StepIn => self.ide.debug_step_in(),
            DebugAction::StepOut => self.ide.debug_step_out(),
            DebugAction::Stop => {
                self.ide.debug_stop();
                Ok(())
            }
            DebugAction::SelectFrame(frame) => self.ide.debug_select_frame(frame).map(|events| {
                self.handle_ide_events(events);
            }),
            DebugAction::MoreFrames => self.ide.debug_load_more_frames(),
            DebugAction::Expand(reference) => self.ide.debug_expand(reference),
            DebugAction::Collapse(reference) => {
                self.ide.debug_collapse(reference);
                Ok(())
            }
            DebugAction::AddWatch(expression) => self.ide.debug_add_watch(&expression).map(|_| ()),
            DebugAction::EvaluateWatch(id) => self.ide.debug_evaluate_watch(id),
            DebugAction::RemoveWatch(id) => {
                self.ide.debug_remove_watch(id);
                Ok(())
            }
            DebugAction::SetPrediction(on) => {
                self.ide.set_prediction_enabled(on);
                Ok(())
            }
            DebugAction::SetPredictionFor(language, value) => {
                self.ide.set_prediction_for_language(&language, value);
                Ok(())
            }
            DebugAction::Close => {
                self.debug.open = false;
                Ok(())
            }
        };
        if let Err(err) = result {
            self.notify(Notice::Warning(err));
        }
    }

    fn new_terminal(&mut self) {
        self.terminal.open = true;
        match self.ide.open_terminal(24, 80) {
            Ok(id) => {
                self.terminal.active = Some(id);
                self.terminal.error = None;
            }
            Err(err) => {
                self.terminal.error = Some(err.clone());
                self.notify(Notice::Warning(err));
            }
        }
    }

    fn terminal_panel(&mut self, ui: &mut egui::Ui) {
        for action in tasks_ui::terminal_panel(ui, &self.ide, &mut self.terminal) {
            match action {
                TerminalAction::New => self.new_terminal(),
                TerminalAction::Close(id) => self.ide.close_terminal(id),
                TerminalAction::Hide => self.terminal.open = false,
            }
        }
    }

    fn handle_ide_events(&mut self, events: Vec<IdeEvent>) {
        for event in events {
            match event {
                IdeEvent::Notice(notice) => self.notify(notice),
                IdeEvent::Navigate(doc) => {
                    self.show_document(doc);
                    self.views.entry(doc).or_default().scroll_to_caret = true;
                }
                IdeEvent::Review(proposal) => self.review(*proposal),
                _ => {}
            }
        }
    }

    /// Definitions and references from the language server.
    fn references_panel(&mut self, ui: &mut egui::Ui) {
        let Some(list) = self.ide.locations().filter(|l| l.references).cloned() else {
            return;
        };
        let mut open = None;
        ui.horizontal(|ui| {
            ui.strong(&list.title);
            if ui.small_button("×").clicked() {
                self.ide.close_locations();
            }
        });
        let root = self.ide.workspace().map(|w| w.root().to_path_buf());
        egui::ScrollArea::vertical()
            .id_salt("references")
            .show(ui, |ui| {
                for (index, item) in list.items.iter().enumerate() {
                    let shown = root
                        .as_ref()
                        .and_then(|r| item.path.strip_prefix(r).ok())
                        .unwrap_or(&item.path)
                        .display()
                        .to_string();
                    let text = format!(
                        "{shown}:{}:{}  {}",
                        item.position.line + 1,
                        item.position.character + 1,
                        item.preview.as_deref().unwrap_or("")
                    );
                    if ui.selectable_label(false, text).clicked() {
                        open = Some(index);
                    }
                }
            });
        if let Some(index) = open {
            let events = self.ide.open_location(index);
            self.handle_ide_events(events);
        }
    }

    /// Open dialogs for semantic results that wait for the user.
    fn semantic_dialogs(&mut self) {
        if self.dialog.is_some() {
            return;
        }
        if let Some(target) = self.ide.rename_target() {
            self.dialog = Some(Dialog::RenameSymbol {
                input: target.placeholder.clone(),
            });
        } else if self.ide.code_actions().is_some() {
            self.dialog = Some(Dialog::CodeActions(Picker::default()));
        } else if self.ide.locations().is_some_and(|l| !l.references) {
            self.dialog = Some(Dialog::Definitions(Picker::default()));
        }
    }

    fn editor_area(&mut self, ui: &mut egui::Ui) {
        let Some(workspace) = self.ide.workspace() else {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.35);
                ui.heading("Sorite");
                ui.label("Open a folder to start editing.");
                if ui.button("Open Folder…").clicked() {
                    self.run_command(ids::OPEN_FOLDER, &ui.ctx().clone());
                }
            });
            return;
        };
        if !workspace.trust().is_trusted() {
            let theme = self.ide.theme().app.clone();
            let mut trust = false;
            egui::Frame::new().fill(style::color(theme.warning_banner)).inner_margin(6).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Restricted mode: files are editable, but language servers and other tools that can run code from this folder are off.");
                    trust = ui.button("Trust this folder").clicked();
                });
            });
            if trust {
                self.dialog = Some(Dialog::ConfirmTrust);
            }
        }

        // Tab bar.
        let mut activate = None;
        let mut close = None;
        egui::ScrollArea::horizontal()
            .id_salt("tabs")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for id in &self.tabs {
                        let Some(doc) = self.ide.document(*id) else {
                            continue;
                        };
                        let dirty = if doc.is_dirty() { " •" } else { "" };
                        let label = format!("{}{dirty}", doc.file_name());
                        let selected = self.active == Some(*id);
                        let response = ui
                            .selectable_label(selected, label)
                            .on_hover_text(doc.path.display().to_string());
                        if response.clicked() {
                            activate = Some(*id);
                        }
                        if response.middle_clicked()
                            || ui.small_button("×").on_hover_text("Close").clicked()
                        {
                            close = Some(*id);
                        }
                        ui.separator();
                    }
                });
            });
        if let Some(id) = activate {
            self.active = Some(id);
        }
        if let Some(id) = close {
            self.close_document(id, false);
        }
        ui.separator();

        let Some(active) = self.active else {
            ui.centered_and_justified(|ui| {
                ui.weak("Select a file in the explorer.");
            });
            return;
        };
        if let Some(doc) = self.ide.document(active)
            && doc.disk_state != DiskState::InSync
        {
            let theme = self.ide.theme().app.clone();
            let mut reload = false;
            let mut keep = false;
            let mut compare = false;
            let mut save_as = false;
            egui::Frame::new()
                .fill(style::color(theme.warning_banner))
                .inner_margin(6)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| match doc.disk_state {
                        DiskState::ModifiedOnDisk => {
                            ui.label("This file changed on disk and you have unsaved changes.");
                            compare = ui.button("Compare").clicked();
                            reload = ui.button("Reload from disk…").clicked();
                            keep = ui.button("Keep mine").clicked();
                            save_as = ui.button("Save As…").clicked();
                        }
                        DiskState::DeletedOnDisk => {
                            ui.label("This file was deleted on disk. Saving will recreate it.");
                            keep = ui.button("Dismiss").clicked();
                        }
                        DiskState::ReplacedOnDisk => {
                            ui.label(
                                "This path is now a link, folder or special file. Saving there is refused.",
                            );
                            save_as = ui.button("Save As…").clicked();
                        }
                        DiskState::Inaccessible => {
                            ui.label("This file can no longer be read. Your buffer is kept.");
                            save_as = ui.button("Save As…").clicked();
                        }
                        DiskState::InSync => {}
                    });
                });
            if reload {
                self.dialog = Some(Dialog::ConfirmReload(active));
            }
            if compare {
                self.open_compare(active);
            }
            if keep {
                self.ide.keep_buffer_over_disk(active);
            }
            if save_as {
                self.open_save_as(active);
            }
        }
        if self.find.open {
            let query = self.find.fields.query();
            let revision = self.ide.document(active).map(|d| d.revision().0);
            let status = match &self.find_count {
                Some((q, d, r, status)) if *q == query && *d == active && Some(*r) == revision => {
                    status.clone()
                }
                _ => {
                    let status = self.ide.find_in_document(active, &query).map(|m| m.len());
                    self.find_count = revision.map(|r| (query, active, r, status.clone()));
                    status
                }
            };
            if let Some(action) = workflows::find_bar(ui, &mut self.find, &status) {
                self.find_action(action);
            }
            ui.separator();
        }
        let font_size = self.ide.settings().font_size;
        let ghost = self.ghost_view();
        let output = editor::show(
            ui,
            &mut self.ide,
            active,
            &mut self.views,
            font_size,
            ghost.as_ref(),
        );
        self.inline_after_editor(&output, &ui.ctx().clone());
        if let Some(notice) = output.notice.clone() {
            self.notify(notice);
        }
        if output.goto_definition {
            self.run_command(ids::GOTO_DEFINITION, &ui.ctx().clone());
        }
    }

    // ---- dialogs ----------------------------------------------------------------

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        let mut keep_open = true;
        let mut next: Option<Dialog> = None;
        // One modal area per kind of dialog, so a dialog that replaces
        // another does not inherit its size and position.
        let modal = egui::Modal::new(egui::Id::unique((
            "dialog",
            std::mem::discriminant(&dialog),
        )));
        let escape = ctx.input(|i| i.key_pressed(Key::Escape));
        match dialog {
            Dialog::OpenFolder { mut input } => {
                let mut open = None;
                modal.show(ctx, |ui| {
                    ui.heading("Open Folder");
                    let label = ui.label("Folder path:");
                    let response = ui
                        .add(egui::TextEdit::singleline(&mut input).desired_width(480.0))
                        .labelled_by(label.id);
                    response.request_focus();
                    let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ui.horizontal(|ui| {
                        if ui.button("Open").clicked() || enter {
                            open = Some(input.clone());
                        }
                        if ui.button("Browse…").clicked()
                            && let Some(folder) = rfd::FileDialog::new().pick_folder()
                        {
                            open = Some(folder.display().to_string());
                        }
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if let Some(path) = open {
                    self.open_path(&expand_home(path.trim()));
                } else if keep_open {
                    next = Some(Dialog::OpenFolder { input });
                }
            }
            Dialog::ConfirmClose(id) => {
                let name = self
                    .ide
                    .document(id)
                    .map(|d| d.file_name())
                    .unwrap_or_default();
                modal.show(ctx, |ui| {
                    ui.heading("Unsaved changes");
                    ui.label(format!("{name} has unsaved changes."));
                    ui.horizontal(|ui| {
                        if ui.button("Save").clicked() {
                            keep_open = false;
                            if self.save(id) {
                                self.close_document(id, false);
                            }
                        }
                        if ui.button("Discard changes").clicked() {
                            keep_open = false;
                            self.close_document(id, true);
                        }
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if keep_open {
                    next = Some(Dialog::ConfirmClose(id));
                }
            }
            Dialog::ConfirmExit => {
                let unsaved = self.ide.unsaved_paths();
                modal.show(ctx, |ui| {
                    ui.heading("Quit with unsaved changes?");
                    for path in &unsaved {
                        ui.label(path.display().to_string());
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Save all and quit").clicked() {
                            keep_open = false;
                            let errors = self.ide.save_all();
                            if errors.is_empty() {
                                self.allow_close = true;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            } else {
                                for err in errors {
                                    self.notify(Notice::Error(err.to_string()));
                                }
                            }
                        }
                        if ui.button("Quit without saving").clicked() {
                            keep_open = false;
                            self.allow_close = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if keep_open {
                    next = Some(Dialog::ConfirmExit);
                }
            }
            Dialog::SaveConflict { id, external } => {
                let name = self
                    .ide
                    .document(id)
                    .map(|d| d.file_name())
                    .unwrap_or_default();
                let mut action = None;
                modal.show(ctx, |ui| {
                    ui.heading("File changed on disk");
                    ui.label(format!(
                        "{name} was modified by another program since it was opened."
                    ));
                    ui.horizontal(|ui| {
                        if let Some(external) = external
                            && ui.button("Overwrite that version").clicked()
                        {
                            action = Some(ConflictAction::Overwrite(external));
                        }
                        if ui.button("Compare").clicked() {
                            action = Some(ConflictAction::Compare);
                        }
                        if ui.button("Reload (discard mine)").clicked() {
                            action = Some(ConflictAction::Reload);
                        }
                        if ui.button("Save As…").clicked() {
                            action = Some(ConflictAction::SaveAs);
                        }
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                match action {
                    Some(ConflictAction::Overwrite(external)) => {
                        keep_open = false;
                        match self.ide.overwrite(id, external) {
                            Ok(()) => {}
                            // Changed again: ask about the new version.
                            Err(SaveError::Conflict { external, .. }) => {
                                next = Some(Dialog::SaveConflict { id, external });
                            }
                            Err(err) => self.notify(Notice::Error(err.to_string())),
                        }
                    }
                    Some(ConflictAction::Compare) => {
                        keep_open = false;
                        self.open_compare(id);
                        next = self.dialog.take();
                    }
                    Some(ConflictAction::Reload) => {
                        keep_open = false;
                        if let Err(err) = self.ide.reload_async(id) {
                            self.notify(Notice::Error(err.to_string()));
                        }
                    }
                    Some(ConflictAction::SaveAs) => {
                        keep_open = false;
                        self.open_save_as(id);
                        next = self.dialog.take();
                    }
                    None => {}
                }
                if keep_open {
                    next = Some(Dialog::SaveConflict { id, external });
                }
            }
            Dialog::ConfirmTrust => {
                let root = self
                    .ide
                    .workspace()
                    .map(|w| w.root().display().to_string())
                    .unwrap_or_default();
                modal.show(ctx, |ui| {
                    ui.heading("Trust this folder?");
                    ui.label(root.as_str());
                    ui.label(
                        "Trusting lets language servers and build tools run code from this folder, \
                         such as build scripts and procedural macros, with your user's permissions. \
                         Trust is not a sandbox. Only trust code you would run yourself.",
                    );
                    ui.horizontal(|ui| {
                        if ui.button("Trust and run tools").clicked() {
                            keep_open = false;
                            if let Err(err) = self.ide.set_workspace_trust(true) {
                                self.notify(Notice::Error(err));
                            }
                        }
                        if ui.button("Stay restricted").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if keep_open && !escape {
                    next = Some(Dialog::ConfirmTrust);
                }
            }
            Dialog::ConfirmReload(id) => {
                let name = self
                    .ide
                    .document(id)
                    .map(|d| d.file_name())
                    .unwrap_or_default();
                modal.show(ctx, |ui| {
                    ui.heading("Discard your changes?");
                    ui.label(format!(
                        "Reloading {name} replaces your unsaved changes with the version on disk."
                    ));
                    ui.horizontal(|ui| {
                        if ui.button("Reload and discard mine").clicked() {
                            keep_open = false;
                            if let Err(err) = self.ide.reload_async(id) {
                                self.notify(Notice::Error(err.to_string()));
                            }
                        }
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if keep_open {
                    next = Some(Dialog::ConfirmReload(id));
                }
            }
            Dialog::Compare { id, disk, mine } => {
                modal.show(ctx, |ui| {
                    ui.heading("Compare with disk");
                    ui.label(compare_summary(&disk, &mine));
                    ui.columns(2, |columns| {
                        for (ui, (title, text)) in columns
                            .iter_mut()
                            .zip([("On disk", disk.as_str()), ("Yours", mine.as_str())])
                        {
                            ui.strong(title);
                            egui::ScrollArea::both()
                                .id_salt(title)
                                .max_height(420.0)
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(egui::RichText::new(text).monospace())
                                            .extend(),
                                    );
                                });
                        }
                    });
                    if ui.button("Close").clicked() {
                        keep_open = false;
                    }
                });
                if keep_open {
                    next = Some(Dialog::Compare { id, disk, mine });
                }
            }
            Dialog::SaveAs { id, mut input } => {
                let mut submit = false;
                modal.show(ctx, |ui| {
                    ui.heading("Save As");
                    let label = ui.label("New file path (must not exist yet):");
                    let response = ui
                        .add(egui::TextEdit::singleline(&mut input).desired_width(480.0))
                        .labelled_by(label.id);
                    response.request_focus();
                    let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ui.horizontal(|ui| {
                        if ui.button("Save").clicked() || enter {
                            submit = true;
                        }
                        if ui.button("Browse…").clicked() {
                            let current = PathBuf::from(input.trim());
                            let mut picker = rfd::FileDialog::new();
                            if let Some(dir) = current.parent().filter(|d| d.is_dir()) {
                                picker = picker.set_directory(dir);
                            }
                            if let Some(name) = current.file_name() {
                                picker = picker.set_file_name(name.to_string_lossy());
                            }
                            if let Some(chosen) = picker.save_file() {
                                input = chosen.display().to_string();
                                submit = true;
                            }
                        }
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if submit {
                    match self.ide.save_as(id, &expand_home(input.trim())) {
                        Ok(()) => keep_open = false,
                        Err(err) => self.notify(Notice::Error(err.to_string())),
                    }
                }
                if keep_open {
                    next = Some(Dialog::SaveAs { id, input });
                }
            }
            Dialog::Palette(mut picker) => {
                let commands: Vec<(String, String)> = self
                    .ide
                    .commands()
                    .search(&picker.query)
                    .into_iter()
                    .map(|c| {
                        let shortcut = c
                            .shortcut
                            .as_ref()
                            .map(|s| format!("   {s}"))
                            .unwrap_or_default();
                        let source = match &c.source {
                            ide_core::commands::CommandSource::Extension(ext) => {
                                format!("   [{ext}]")
                            }
                            ide_core::commands::CommandSource::BuiltIn => String::new(),
                        };
                        (c.id.clone(), format!("{}{shortcut}{source}", c.title))
                    })
                    .collect();
                let labels: Vec<String> = commands.iter().map(|(_, l)| l.clone()).collect();
                let mut picked = Picked::Nothing;
                modal.show(ctx, |ui| {
                    ui.set_width(520.0);
                    picked = workflows::picker(ui, &mut picker, "Type a command", &labels);
                });
                match picked {
                    Picked::Chosen(i) => self.run_command(&commands[i].0, ctx),
                    Picked::Cancelled => {}
                    Picked::Nothing => next = Some(Dialog::Palette(picker)),
                }
            }
            Dialog::QuickOpen(mut picker) => {
                let root = self.ide.workspace().map(|w| w.root().to_path_buf());
                let files = self.ide.quick_open(&picker.query, 200);
                let labels: Vec<String> = files
                    .iter()
                    .map(|p| {
                        root.as_ref()
                            .and_then(|r| p.strip_prefix(r).ok())
                            .unwrap_or(p)
                            .display()
                            .to_string()
                    })
                    .collect();
                let mut picked = Picked::Nothing;
                modal.show(ctx, |ui| {
                    ui.set_width(560.0);
                    picked = workflows::picker(ui, &mut picker, "Go to file", &labels);
                    if labels.is_empty() {
                        ui.weak(if picker.query.is_empty() {
                            "Listing files…"
                        } else {
                            "No matching files"
                        });
                    }
                });
                match picked {
                    Picked::Chosen(i) => self.open_file(&files[i]),
                    Picked::Cancelled => {}
                    Picked::Nothing => next = Some(Dialog::QuickOpen(picker)),
                }
            }
            Dialog::RenameSymbol { mut input } => {
                let mut submit = false;
                modal.show(ctx, |ui| {
                    ui.heading("Rename Symbol");
                    let response = workflows::named(
                        ui.add(egui::TextEdit::singleline(&mut input).desired_width(360.0)),
                        "New name",
                    );
                    response.request_focus();
                    submit = ui.input(|i| i.key_pressed(Key::Enter));
                    ui.weak("The changes are shown for review before anything is applied.");
                });
                if submit {
                    if let Err(err) = self.ide.rename(&input) {
                        self.notify(Notice::Warning(err));
                    }
                } else if escape {
                    self.ide.cancel_rename();
                } else {
                    next = Some(Dialog::RenameSymbol { input });
                }
            }
            Dialog::CodeActions(mut picker) => {
                let actions = self.ide.code_actions().unwrap_or_default();
                let labels: Vec<String> = actions
                    .iter()
                    .map(|a| {
                        let mut label = a.title.clone();
                        if a.preferred {
                            label.push_str("  (preferred)");
                        }
                        if let Some(reason) = &a.disabled {
                            label.push_str(&format!("  — unavailable: {reason}"));
                        }
                        label
                    })
                    .collect();
                let filtered: Vec<usize> = labels
                    .iter()
                    .enumerate()
                    .filter(|(_, l)| {
                        picker.query.is_empty()
                            || ide_core::search::fuzzy_score(&picker.query, l).is_some()
                    })
                    .map(|(i, _)| i)
                    .collect();
                let shown: Vec<String> = filtered.iter().map(|&i| labels[i].clone()).collect();
                let mut picked = Picked::Nothing;
                modal.show(ctx, |ui| {
                    ui.set_width(520.0);
                    ui.strong("Quick Fix");
                    picked = workflows::picker(ui, &mut picker, "Filter actions", &shown);
                });
                match picked {
                    Picked::Chosen(i) => match self.ide.choose_code_action(filtered[i]) {
                        Ok(events) => self.handle_ide_events(events),
                        Err(err) => {
                            self.notify(Notice::Warning(err));
                            next = Some(Dialog::CodeActions(picker));
                        }
                    },
                    Picked::Cancelled => self.ide.close_code_actions(),
                    Picked::Nothing => next = Some(Dialog::CodeActions(picker)),
                }
            }
            Dialog::RunTask(mut picker) => {
                let configs: Vec<(ide_core::tasks::TaskId, String)> = self
                    .ide
                    .task_configs()
                    .iter()
                    .map(|c| (c.id.clone(), format!("{} ({})", c.label, c.action.label())))
                    .collect();
                let filtered: Vec<usize> = configs
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, l))| {
                        picker.query.is_empty()
                            || ide_core::search::fuzzy_score(&picker.query, l).is_some()
                    })
                    .map(|(i, _)| i)
                    .collect();
                let shown: Vec<String> = filtered.iter().map(|&i| configs[i].1.clone()).collect();
                let mut picked = Picked::Nothing;
                modal.show(ctx, |ui| {
                    ui.set_width(520.0);
                    ui.strong("Run Task");
                    picked = workflows::picker(ui, &mut picker, "Filter tasks", &shown);
                });
                match picked {
                    Picked::Chosen(i) => {
                        let task = configs[filtered[i]].0.clone();
                        self.tasks.selected = Some(task.clone());
                        self.run_task(&task);
                    }
                    Picked::Cancelled => {}
                    Picked::Nothing => next = Some(Dialog::RunTask(picker)),
                }
            }
            Dialog::TaskEditor(mut draft) => {
                let mut action = DraftAction::None;
                modal.show(ctx, |ui| {
                    ui.set_width(560.0);
                    action = tasks_ui::task_editor(ui, &mut draft);
                });
                match action {
                    DraftAction::Save => {
                        let base = draft
                            .id
                            .as_ref()
                            .and_then(|id| self.ide.task_config(id))
                            .cloned();
                        let config = draft.to_config(base.as_ref());
                        let result = match &draft.id {
                            Some(_) => self.ide.update_task(config.clone()).map(|()| config.id),
                            None => self.ide.add_custom_task(config),
                        };
                        match result {
                            Ok(id) => self.tasks.selected = Some(id),
                            Err(err) => {
                                draft.error = Some(err);
                                next = Some(Dialog::TaskEditor(draft));
                            }
                        }
                    }
                    DraftAction::Delete => {
                        if let Some(id) = &draft.id
                            && let Err(err) = self.ide.remove_custom_task(id)
                        {
                            self.notify(Notice::Warning(err));
                        }
                    }
                    DraftAction::Cancel => {}
                    DraftAction::None => next = Some(Dialog::TaskEditor(draft)),
                }
            }
            Dialog::Definitions(mut picker) => {
                let root = self.ide.workspace().map(|w| w.root().to_path_buf());
                let list = self.ide.locations().cloned();
                let items: Vec<String> = list
                    .iter()
                    .flat_map(|l| &l.items)
                    .map(|item| {
                        let shown = root
                            .as_ref()
                            .and_then(|r| item.path.strip_prefix(r).ok())
                            .unwrap_or(&item.path)
                            .display()
                            .to_string();
                        format!(
                            "{shown}:{}  {}",
                            item.position.line + 1,
                            item.preview.as_deref().unwrap_or("")
                        )
                    })
                    .collect();
                let mut picked = Picked::Nothing;
                modal.show(ctx, |ui| {
                    ui.set_width(560.0);
                    ui.strong(list.as_ref().map_or("Definitions", |l| l.title.as_str()));
                    picked = workflows::picker(ui, &mut picker, "Filter", &items);
                });
                match picked {
                    Picked::Chosen(i) => {
                        let events = self.ide.open_location(i);
                        self.ide.close_locations();
                        self.handle_ide_events(events);
                    }
                    Picked::Cancelled => self.ide.close_locations(),
                    Picked::Nothing => next = Some(Dialog::Definitions(picker)),
                }
            }
            Dialog::GoToLine { mut input } => {
                let mut submit = false;
                let lines = self
                    .active
                    .and_then(|d| self.ide.document(d))
                    .map_or(0, |d| d.text.len_lines());
                modal.show(ctx, |ui| {
                    let label = ui.label(format!("Go to line (1–{lines}), optionally line:column"));
                    let response = ui
                        .add(egui::TextEdit::singleline(&mut input).desired_width(240.0))
                        .labelled_by(label.id);
                    response.request_focus();
                    submit = ui.input(|i| i.key_pressed(Key::Enter));
                });
                match (submit, workflows::parse_line_column(&input), self.active) {
                    (true, Some((line, column)), Some(doc)) => {
                        self.ide.go_to_line(doc, line, column);
                        self.views.entry(doc).or_default().scroll_to_caret = true;
                    }
                    _ if escape => {}
                    _ => next = Some(Dialog::GoToLine { input }),
                }
            }
            Dialog::Name {
                kind,
                path,
                mut input,
            } => {
                let mut submit = false;
                let title = match kind {
                    NameKind::NewFile => "New File",
                    NameKind::NewFolder => "New Folder",
                    NameKind::Rename => "Rename",
                };
                modal.show(ctx, |ui| {
                    ui.heading(title);
                    ui.label(path.display().to_string());
                    let response = workflows::named(
                        ui.add(egui::TextEdit::singleline(&mut input).desired_width(360.0)),
                        title,
                    );
                    response.request_focus();
                    let enter = ui.input(|i| i.key_pressed(Key::Enter));
                    ui.horizontal(|ui| {
                        if ui
                            .button(if kind == NameKind::Rename {
                                "Rename"
                            } else {
                                "Create"
                            })
                            .clicked()
                            || enter
                        {
                            submit = true;
                        }
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                let mut done = false;
                if submit {
                    let name = input.trim();
                    let result = match kind {
                        NameKind::NewFile => self.ide.create_file(&path, name).map(|_| ()),
                        NameKind::NewFolder => self.ide.create_folder(&path, name).map(|_| ()),
                        NameKind::Rename => self.ide.rename_path(&path, name).map(|_| ()),
                    };
                    match result {
                        Ok(()) => done = true,
                        Err(err) => self.notify(Notice::Warning(err.to_string())),
                    }
                }
                if !done && keep_open && !escape {
                    next = Some(Dialog::Name { kind, path, input });
                }
            }
            Dialog::ConfirmDelete { path, unsaved } => {
                let mut delete = false;
                modal.show(ctx, |ui| {
                    ui.heading("Delete permanently?");
                    ui.label(path.display().to_string());
                    ui.label("This cannot be undone.");
                    if unsaved {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            "Open files inside have unsaved changes; they will be lost.",
                        );
                    }
                    ui.horizontal(|ui| {
                        delete = ui.button("Delete").clicked();
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if delete {
                    if let Err(err) = self.ide.delete_path(&path, unsaved) {
                        self.notify(Notice::Warning(err.to_string()));
                    }
                } else if keep_open && !escape {
                    next = Some(Dialog::ConfirmDelete { path, unsaved });
                }
            }
            Dialog::Recovery => {
                let entries = self.ide.recoverable().to_vec();
                let mut recover = None;
                let mut discard = None;
                modal.show(ctx, |ui| {
                    ui.heading("Recover unsaved changes");
                    ui.label("Sorite found changes that were not saved when it last closed. Recovering never changes the file on disk.");
                    for entry in &entries {
                        ui.horizontal(|ui| {
                            let name = if entry.untitled {
                                "Untitled buffer".to_owned()
                            } else {
                                entry.path.display().to_string()
                            };
                            ui.label(name);
                            if ui.button("Recover").clicked() {
                                recover = Some(entry.key.clone());
                            }
                            if ui.button("Discard").clicked() {
                                discard = Some(entry.key.clone());
                            }
                        });
                    }
                    if ui.button("Later").clicked() {
                        keep_open = false;
                    }
                });
                if let Some(key) = recover {
                    match self.ide.recover(&key) {
                        Ok(doc) => self.show_document(doc),
                        Err(err) => self.notify(Notice::Warning(err)),
                    }
                }
                if let Some(key) = discard {
                    self.ide.discard_recovery(&key);
                }
                if keep_open && !escape && !self.ide.recoverable().is_empty() {
                    next = Some(Dialog::Recovery);
                }
            }
            Dialog::Review(mut review) => {
                let root = self.ide.workspace().map(|w| w.root().to_path_buf());
                let mut action = None;
                modal.show(ctx, |ui| {
                    action = workflows::review(ui, &mut review, root.as_deref());
                });
                match action {
                    Some(ReviewAction::Apply) => {
                        let accepted = |c: usize, e: usize| review.is_accepted(c, e);
                        // Bound to what the dialog showed: a file changed on
                        // disk or in the editor meanwhile is refused.
                        match self
                            .ide
                            .apply_reviewed(&review.proposal, &accepted, &review.preview)
                        {
                            Ok(_) => {
                                self.notify(Notice::Info(format!(
                                    "Applied “{}”. Review and save the changed files; Edit > Undo Last Multi-File Change reverts it.",
                                    review.proposal.title
                                )));
                                let files = self.proposal_files(&review.proposal);
                                self.agent_review_done(Some(files));
                            }
                            Err(conflicts) => {
                                self.notify(Notice::Warning(format!(
                                    "Nothing was changed: {}",
                                    conflicts
                                        .iter()
                                        .map(ToString::to_string)
                                        .collect::<Vec<_>>()
                                        .join("; ")
                                )));
                                self.agent_review_done(None);
                            }
                        }
                    }
                    Some(ReviewAction::Cancel) => self.agent_review_done(None),
                    None => next = Some(Dialog::Review(review)),
                }
            }
            Dialog::AiPreview { prepared, pending } => {
                let destination = prepared.destination();
                let redactions = prepared.bundle.redactions();
                let history = prepared.request.messages.len().saturating_sub(1);
                let mut send = false;
                modal.show(ctx, |ui| {
                    ui.set_width(620.0);
                    ui.heading(prepared.title.as_str());
                    ui.label(format!(
                        "The request below is sent to {destination}, exactly as shown. Nothing else from your workspace is sent, and no file will be changed without your review."
                    ));
                    if history > 0 {
                        ui.label(format!("It includes {history} earlier message(s) of this conversation."));
                    }
                    if redactions > 0 {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            format!("{redactions} secret-looking value(s) were replaced with [REDACTED] before sending."),
                        );
                    }
                    egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(prepared.preview()).monospace()).selectable(true).wrap());
                    });
                    ui.horizontal(|ui| {
                        send = ui.button("Send").clicked();
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if send {
                    self.send_prepared(*prepared, *pending);
                } else if keep_open && !escape {
                    next = Some(Dialog::AiPreview { prepared, pending });
                }
            }
            Dialog::AiInstruction { mut input } => {
                let mut submit = false;
                modal.show(ctx, |ui| {
                    ui.set_width(520.0);
                    ui.heading("Edit with AI");
                    ui.label("Describe the change. The answer is a proposal you review; nothing changes until you apply it.");
                    let field = ui.add(
                        egui::TextEdit::multiline(&mut input)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY),
                    );
                    workflows::named(field.clone(), "Change to make");
                    field.request_focus();
                    ui.horizontal(|ui| {
                        submit = ui.button("Preview Request…").clicked();
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if submit && !input.trim().is_empty() {
                    self.ai_edit_selection(input.trim().to_owned(), ctx);
                } else if keep_open && !escape {
                    next = Some(Dialog::AiInstruction { input });
                }
            }
            Dialog::AllowInline {
                destination,
                remote,
            } => {
                let mut allow = false;
                modal.show(ctx, |ui| {
                    ui.set_width(560.0);
                    ui.heading("Allow inline suggestions in this folder?");
                    ui.label(format!(
                        "Each suggestion sends about 50 lines around the caret of the file you are editing to {destination}. Ignored and secret files are never sent, and nothing is saved."
                    ));
                    if remote {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            "This provider is not on this computer. Automatic suggestions also need `auto_remote = true` under [ai.inline].",
                        );
                    }
                    ui.label("Ends when you close Sorite, switch folders, change permissions or choose AI: Stop Inline Suggestions.");
                    ui.horizontal(|ui| {
                        allow = ui.button("Allow").clicked();
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if allow {
                    self.allow_inline();
                } else if keep_open && !escape {
                    next = Some(Dialog::AllowInline {
                        destination,
                        remote,
                    });
                }
            }
            Dialog::AllowDebugger { destinations, then } => {
                let mut allow = false;
                modal.show(ctx, |ui| {
                    ui.set_width(560.0);
                    ui.heading("Allow sharing debugger state with AI?");
                    ui.label("When you ask a debugger question, the paused program's stack, the values of the selected frame that were read without running program code, and Sorite's prediction may be sent to:");
                    for destination in &destinations {
                        ui.label(format!("• {destination}"));
                    }
                    ui.label("Each request is still previewed before it is sent. The AI cannot evaluate expressions, step, pause, resume, change variables or set breakpoints.");
                    ui.label("Ends when you close Sorite, switch folders, change permissions or choose AI: Stop Sharing Debugger State.");
                    ui.horizontal(|ui| {
                        allow = ui.button("Allow").clicked();
                        if ui.button("Cancel").clicked() {
                            keep_open = false;
                        }
                    });
                });
                if allow {
                    self.allow_debugger_sharing();
                    if let Some(command) = then {
                        self.ai_command(command, ctx);
                    }
                } else if keep_open && !escape {
                    next = Some(Dialog::AllowDebugger { destinations, then });
                }
            }
            Dialog::Extensions => {
                let mut toggle = None;
                modal.show(ctx, |ui| {
                    ui.set_width(560.0);
                    ui.heading("Extensions");
                    ui.label(format!(
                        "User extensions are read from {}",
                        self.ide.config_paths().extensions().display()
                    ));
                    ui.separator();
                    for record in self.ide.extensions().records() {
                        ui.horizontal(|ui| {
                            let name = record
                                .manifest
                                .as_ref()
                                .map_or(record.id.as_str(), |m| m.name.as_str());
                            let version = record
                                .manifest
                                .as_ref()
                                .map(|m| m.version.clone())
                                .unwrap_or_default();
                            match &record.state {
                                ExtensionState::Enabled
                                | ExtensionState::Disabled
                                | ExtensionState::MissingDependency(_) => {
                                    // A waiting extension is on; it activates
                                    // once what it requires is enabled.
                                    let mut enabled = record.state != ExtensionState::Disabled;
                                    if ui
                                        .checkbox(&mut enabled, format!("{name} {version}"))
                                        .changed()
                                    {
                                        toggle = Some((record.id.clone(), enabled));
                                    }
                                    ui.weak(&record.id);
                                    if let ExtensionState::MissingDependency(reason) = &record.state
                                    {
                                        ui.colored_label(ui.visuals().warn_fg_color, reason);
                                    }
                                }
                                ExtensionState::Incompatible(reason)
                                | ExtensionState::Invalid(reason) => {
                                    ui.label(format!("{name} {version}"));
                                    ui.colored_label(ui.visuals().warn_fg_color, reason);
                                }
                            }
                        });
                    }
                    ui.separator();
                    if ui.button("Close").clicked() {
                        keep_open = false;
                    }
                });
                if let Some((id, enabled)) = toggle
                    && let Err(err) = self.ide.set_extension_enabled(&id, enabled)
                {
                    self.notify(Notice::Error(err));
                }
                if keep_open && !escape {
                    next = Some(Dialog::Extensions);
                }
            }
        }
        if self.dialog.is_none() {
            self.dialog = next;
        }
    }

    fn notices_overlay(&mut self, ctx: &egui::Context) {
        self.notices
            .retain(|(notice, at)| matches!(notice, Notice::Error(_)) || at.elapsed() < NOTICE_TTL);
        if self.notices.is_empty() {
            return;
        }
        if self
            .notices
            .iter()
            .any(|(n, _)| !matches!(n, Notice::Error(_)))
        {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        let mut dismiss = None;
        egui::Area::new(egui::Id::unique("notices"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-12.0, -36.0))
            .show(ctx, |ui| {
                for (index, (notice, _)) in self.notices.iter().enumerate() {
                    let color = match notice {
                        Notice::Error(_) => ui.visuals().error_fg_color,
                        Notice::Warning(_) => ui.visuals().warn_fg_color,
                        Notice::Info(_) => ui.visuals().text_color(),
                    };
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_max_width(420.0);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(RichText::new(notice.text()).color(color)).wrap(),
                            );
                            if ui.small_button("×").clicked() {
                                dismiss = Some(index);
                            }
                        });
                    });
                }
            });
        if let Some(index) = dismiss {
            self.notices.remove(index);
        }
    }

    /// Called at the start of a frame: in typing mode, apply one keystroke so
    /// the frame includes re-highlighting and re-layout of the edited text.
    fn perf_before_frame(&mut self) {
        self.perf.frame_started = Some(Instant::now());
        self.perf.synthetic_input = false;
        if let (Some(remaining), Some(doc)) = (self.perf.typing, self.active)
            && remaining > 0
            && self.perf.frames >= 3
        {
            let ch = if remaining % 6 == 0 { " " } else { "x" };
            self.ide
                .edit(doc, ide_core::text::EditCommand::Type(ch.into()));
            self.perf.synthetic_input = true;
            self.views.entry(doc).or_default().scroll_to_caret = true;
        }
    }

    fn perf_hooks(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        self.perf.frames += 1;
        if self.perf.reported {
            return;
        }
        if let Some(remaining) = self.perf.typing {
            if self.active.is_none() {
                println!(
                    "{{\"metric\":\"typing\",\"error\":\"open a file: axiom --perf-typing N FILE\"}}"
                );
                self.perf.reported = true;
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            if self.perf.frames > 3 {
                let ui_ms = self
                    .perf
                    .frame_started
                    .map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
                // cpu_usage describes the previous frame (ui + tessellation + paint submission).
                // Parsing runs on the syntax worker; this is its latest
                // parse, not time spent in this frame.
                let parse_ms = self
                    .active
                    .and_then(|d| self.ide.syntax_parse_time(d))
                    .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
                self.perf
                    .typing_samples
                    .push((ui_ms, frame.info().cpu_usage, parse_ms));
                self.perf.typing = Some(remaining - 1);
            }
            if remaining > 1 || self.perf.frames <= 3 {
                ctx.request_repaint();
                return;
            }
            let mut ui_times: Vec<f64> = self.perf.typing_samples.iter().map(|s| s.0).collect();
            let mut parse: Vec<f64> = self.perf.typing_samples.iter().map(|s| s.2).collect();
            let mut cpu: Vec<f64> = self
                .perf
                .typing_samples
                .iter()
                .filter_map(|s| s.1)
                .map(|c| f64::from(c) * 1000.0)
                .collect();
            let stats = |v: &mut Vec<f64>| {
                v.sort_by(f64::total_cmp);
                if v.is_empty() {
                    return "null".to_owned();
                }
                let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
                format!(
                    "{{\"median_ms\":{:.3},\"p95_ms\":{:.3},\"max_ms\":{:.3},\"samples\":{}}}",
                    q(0.5),
                    q(0.95),
                    v[v.len() - 1],
                    v.len()
                )
            };
            let lines = self
                .active
                .and_then(|d| self.ide.document(d))
                .map_or(0, |d| d.text.len_lines());
            println!(
                "{{\"metric\":\"typing\",\"document_lines\":{lines},\"ui_pass\":{},\"frame_cpu\":{},\"syntax_reparse\":{}}}",
                stats(&mut ui_times),
                stats(&mut cpu),
                stats(&mut parse)
            );
            self.perf.reported = true;
            self.allow_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if self.perf.startup {
            if self.perf.frames == 1 {
                self.perf.first_ui_done = Some(self.perf.process_start.elapsed());
                ctx.request_repaint();
            } else {
                // The previous frame has been presented.
                let presented = self.perf.process_start.elapsed();
                let memory = process_tree_memory(std::process::id());
                println!(
                    "{{\"metric\":\"startup\",\"first_ui_built_ms\":{:.1},\"first_frame_presented_ms\":{:.1},\"rss_kib\":{},\"pss_kib\":{}}}",
                    self.perf.first_ui_done.unwrap_or_default().as_secs_f64() * 1000.0,
                    presented.as_secs_f64() * 1000.0,
                    memory.as_ref().map_or(0, ProcessTreeMemory::total_rss_kib),
                    memory
                        .as_ref()
                        .and_then(ProcessTreeMemory::total_pss_kib)
                        .map_or_else(|| "null".into(), |v| v.to_string()),
                );
                self.perf.reported = true;
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        } else if let Some(seconds) = self.perf.idle_memory {
            let wait = Duration::from_secs(seconds);
            let elapsed = self.perf.process_start.elapsed();
            if elapsed >= wait {
                if let Some(tree) = process_tree_memory(std::process::id()) {
                    for p in &tree.processes {
                        println!(
                            "{{\"metric\":\"idle_memory_process\",\"pid\":{},\"name\":\"{}\",\"rss_kib\":{},\"pss_kib\":{}}}",
                            p.pid,
                            p.name,
                            p.rss_kib,
                            p.pss_kib.map_or_else(|| "null".into(), |v| v.to_string())
                        );
                    }
                    println!(
                        "{{\"metric\":\"idle_memory\",\"after_s\":{seconds},\"frames\":{},\"processes\":{},\"rss_kib\":{},\"pss_kib\":{}}}",
                        self.perf.frames,
                        tree.processes.len(),
                        tree.total_rss_kib(),
                        tree.total_pss_kib()
                            .map_or_else(|| "null".into(), |v| v.to_string())
                    );
                }
                self.perf.reported = true;
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.request_repaint_after(wait - elapsed);
            }
        }
    }
}

/// The egui shortcut for a chord, if egui knows the key.
fn to_shortcut(chord: &KeyChord) -> Option<KeyboardShortcut> {
    let key = Key::from_name(&chord.key)?;
    let mut modifiers = Modifiers::NONE;
    if chord.primary {
        modifiers = modifiers.plus(Modifiers::COMMAND);
    }
    if chord.shift {
        modifiers = modifiers.plus(Modifiers::SHIFT);
    }
    if chord.alt {
        modifiers = modifiers.plus(Modifiers::ALT);
    }
    Some(KeyboardShortcut::new(modifiers, key))
}

fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

impl eframe::App for AxiomApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.perf_before_frame();
        if std::env::var_os("AXIOM_DEBUG_REPAINT").is_some() {
            eprintln!(
                "frame {} at {:.0} ms causes {:?}",
                self.perf.frames,
                self.perf.process_start.elapsed().as_secs_f64() * 1000.0,
                ctx.repaint_causes()
            );
        }
        if self.applied_theme != self.ide.theme().id {
            style::apply(&ctx, self.ide.theme());
            self.applied_theme = self.ide.theme().id.clone();
        }
        self.process_events(&ctx);
        self.handle_close_request(&ctx);
        self.handle_shortcuts(&ctx);
        self.semantic_dialogs();

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        if self.show_problems {
            egui::Panel::bottom("problems")
                .resizable(true)
                .default_size(160.0)
                .show(ui, |ui| self.problems_panel(ui));
        }
        if self.tasks.open {
            egui::Panel::bottom("tasks")
                .resizable(true)
                .default_size(220.0)
                .show(ui, |ui| self.tasks_panel(ui));
        }
        if self.debug.open {
            egui::Panel::bottom("debug")
                .resizable(true)
                .default_size(300.0)
                .show(ui, |ui| self.debug_panel(ui));
        }
        if self.terminal.open {
            egui::Panel::bottom("terminal")
                .resizable(true)
                .default_size(260.0)
                .show(ui, |ui| self.terminal_panel(ui));
        } else {
            self.terminal.focused = false;
        }
        if self.ide.locations().is_some_and(|l| l.references) {
            egui::Panel::bottom("references")
                .resizable(true)
                .default_size(160.0)
                .show(ui, |ui| self.references_panel(ui));
        }
        if self.agent.open {
            egui::Panel::right("agent")
                .resizable(true)
                .default_size(380.0)
                .show(ui, |ui| self.agent_panel(ui));
        }
        if self.chat.open {
            egui::Panel::right("ai")
                .resizable(true)
                .default_size(360.0)
                .show(ui, |ui| self.ai_panel(ui));
        }
        if self.search.open && self.ide.workspace().is_some() {
            egui::Panel::left("search")
                .resizable(true)
                .default_size(320.0)
                .show(ui, |ui| self.search_panel(ui));
        }
        if self.ide.workspace().is_some() {
            egui::Panel::left("explorer")
                .resizable(true)
                .default_size(240.0)
                .show(ui, |ui| {
                    let active_path = self
                        .active
                        .and_then(|id| self.ide.document(id))
                        .map(|d| d.path.clone());
                    let dirty: HashSet<PathBuf> = self
                        .ide
                        .documents()
                        .filter(|d| d.is_dirty())
                        .map(|d| d.path.clone())
                        .collect();
                    let Some(workspace) = self.ide.workspace_mut() else {
                        return;
                    };
                    let root = workspace.root().to_path_buf();
                    let mut header_action = None;
                    ui.horizontal(|ui| {
                        ui.strong(workspace.name().to_owned());
                        if ui.small_button("+").on_hover_text("New File…").clicked() {
                            header_action = Some(NameKind::NewFile);
                        }
                        if ui
                            .small_button("+ Folder")
                            .on_hover_text("New Folder…")
                            .clicked()
                        {
                            header_action = Some(NameKind::NewFolder);
                        }
                    });
                    ui.separator();
                    let actions = explorer::show(
                        ui,
                        &workspace.tree,
                        &mut self.explorer,
                        active_path.as_deref(),
                        &dirty,
                    );
                    if let Some(kind) = header_action {
                        self.ask_name(kind, root);
                    }
                    for action in actions {
                        match action {
                            ExplorerAction::Open(path) => self.open_file(&path),
                            ExplorerAction::Load(node) => {
                                if let Err(err) = self.ide.expand_directory(node) {
                                    log::debug!("directory listing deferred: {err}");
                                }
                            }
                            ExplorerAction::NewFile(dir) => self.ask_name(NameKind::NewFile, dir),
                            ExplorerAction::NewFolder(dir) => {
                                self.ask_name(NameKind::NewFolder, dir)
                            }
                            ExplorerAction::Rename(path) => self.ask_name(NameKind::Rename, path),
                            ExplorerAction::Delete(path) => self.ask_delete(path),
                        }
                    }
                });
        }
        egui::CentralPanel::default().show(ui, |ui| self.editor_area(ui));

        self.dialogs(&ctx);
        self.notices_overlay(&ctx);
        self.perf_hooks(&ctx, frame);

        // Syntax and file work run in the background; their waker repaints.
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.ide.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::{DecisionSource, Resolved, compare_summary, trust_label};
    use ide_core::trust::Decision;

    #[test]
    fn trust_label_distinguishes_inherited_and_explicit() {
        let inherited = Resolved {
            decision: Decision::Granted,
            source: DecisionSource::Inherited("/work".into()),
        };
        let (label, detail) = trust_label(Some(inherited));
        assert_eq!(label, "trusted");
        assert!(detail.contains("inherited from /work"), "{detail}");
        let explicit = Resolved {
            decision: Decision::Denied,
            source: DecisionSource::Explicit,
        };
        assert_eq!(
            trust_label(Some(explicit)),
            ("restricted", "restricted: set for this folder".to_owned())
        );
        assert_eq!(trust_label(None).0, "restricted");
    }

    #[test]
    fn compare_summary_reports_the_first_differing_line() {
        assert_eq!(
            compare_summary("a\nb\n", "a\nb\n"),
            "The contents are identical."
        );
        assert_eq!(
            compare_summary("a\nb\nc\n", "a\nX\nc\n"),
            "First difference at line 2. On disk: 3 lines, yours: 3 lines."
        );
        assert_eq!(
            compare_summary("a\n", "a\nb\n"),
            "First difference at line 2. On disk: 1 lines, yours: 2 lines."
        );
    }
}

#[path = "ai_ui.rs"]
mod ai_ui;

#[path = "agent_ui.rs"]
mod agent_ui;

#[cfg(test)]
#[path = "ui_tests.rs"]
mod ui_tests;
