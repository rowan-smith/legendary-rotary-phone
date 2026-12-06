//! Tasks panel, task editor and terminal panel.
//!
//! Everything here renders core state and sends intents: running,
//! cancelling and configuring go through `Ide`, which checks trust and
//! limits. Nothing is language-specific.

use std::path::PathBuf;

use eframe::egui::{self, Event, Key, RichText};
use ide_core::Ide;
use ide_core::languages::provider::{OutputStream, TaskAction, TaskSeverity, TestOutcome};
use ide_core::tasks::{EnvOverride, RunId, RunState, TaskCommand, TaskConfig, TaskId};
use ide_core::terminals::{TermKey, TerminalId, key_bytes};

use crate::workflows::named;

/// Output beyond this is not drawn (the run keeps more; see the marker).
const DRAWN_OUTPUT: usize = 200 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskTab {
    #[default]
    Output,
    Errors,
    Problems,
    Tests,
}

#[derive(Debug, Default)]
pub struct TasksPanel {
    pub open: bool,
    /// The task the Run button starts.
    pub selected: Option<TaskId>,
    /// The run whose results are shown.
    pub run: Option<RunId>,
    pub tab: TaskTab,
    /// The selected task's toolchain line and the toolchains its project
    /// can use. Re-read every few seconds; reading them touches the disk
    /// (nothing is run).
    toolchain: Option<ToolchainLine>,
}

#[derive(Debug)]
struct ToolchainLine {
    project: String,
    read_at: std::time::Instant,
    text: String,
    candidates: Vec<ide_core::languages::provider::ToolchainCandidate>,
    selected: Option<PathBuf>,
}

impl TasksPanel {
    /// Re-read the toolchain line on the next frame.
    pub fn refresh_toolchain(&mut self) {
        self.toolchain = None;
    }
}

/// What the tasks panel asks the app to do.
#[derive(Debug)]
pub enum TasksAction {
    Run(TaskId),
    Cancel(RunId),
    Configure(Option<TaskId>),
    NewCustom,
    OpenProblem(RunId, usize),
    OpenTest(RunId, usize),
    /// Use this toolchain for the project (`None`: forget the choice).
    SelectToolchain(String, Option<PathBuf>),
    Close,
}

fn state_text(state: &RunState) -> String {
    match state {
        RunState::Exited {
            success: true,
            status,
            ..
        } => format!("succeeded ({status})"),
        RunState::Exited { status, .. } => format!("failed ({status})"),
        other => other.label(),
    }
}

pub fn tasks_panel(ui: &mut egui::Ui, ide: &Ide, panel: &mut TasksPanel) -> Vec<TasksAction> {
    let mut actions = Vec::new();
    let configs = ide.task_configs();
    if panel
        .selected
        .as_ref()
        .is_none_or(|id| ide.task_config(id).is_none())
    {
        panel.selected = configs.first().map(|c| c.id.clone());
    }
    let runs = ide.task_runs();
    if panel.run.is_none_or(|r| runs.iter().all(|v| v.id != r)) {
        panel.run = runs.last().map(|r| r.id);
    }
    ui.horizontal(|ui| {
        ui.strong("Tasks");
        let selected_label = panel
            .selected
            .as_ref()
            .and_then(|id| ide.task_config(id))
            .map_or_else(|| "No tasks".to_owned(), |c| c.label.clone());
        let label = ui.label("Task:");
        egui::ComboBox::from_id_salt("task-select")
            .selected_text(selected_label)
            .show_ui(ui, |ui| {
                for config in configs {
                    let text = format!("{} ({})", config.label, config.action.label());
                    ui.selectable_value(&mut panel.selected, Some(config.id.clone()), text);
                }
            })
            .response
            .labelled_by(label.id);
        let selected = panel.selected.clone();
        if ui
            .add_enabled(selected.is_some(), egui::Button::new("Start"))
            .clicked()
            && let Some(id) = selected.clone()
        {
            actions.push(TasksAction::Run(id));
        }
        if ui
            .add_enabled(selected.is_some(), egui::Button::new("Edit…"))
            .clicked()
        {
            actions.push(TasksAction::Configure(selected.clone()));
        }
        if ui.button("+ Command…").clicked() {
            actions.push(TasksAction::NewCustom);
        }
        let active = panel
            .run
            .and_then(|r| runs.iter().find(|v| v.id == r))
            .filter(|v| v.state.is_active());
        if let Some(view) = active
            && ui.button("Cancel").clicked()
        {
            actions.push(TasksAction::Cancel(view.id));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("×").on_hover_text("Close").clicked() {
                actions.push(TasksAction::Close);
            }
        });
    });
    let project = panel
        .selected
        .as_ref()
        .and_then(|id| ide.task_config(id))
        .and_then(|c| c.project.clone());
    if let Some(project) = project {
        let stale = panel.toolchain.as_ref().is_none_or(|line| {
            line.project != project || line.read_at.elapsed() > std::time::Duration::from_secs(5)
        });
        if stale {
            use ide_core::languages::provider::ToolchainStatus;
            let text = match ide.toolchain_status(&project) {
                Some(Ok(ToolchainStatus::Found { name, version, .. })) => {
                    format!("Toolchain: {name} {}", version.unwrap_or_default())
                }
                Some(Ok(ToolchainStatus::Missing { name, guidance })) => {
                    format!("Toolchain missing ({name}): {guidance}")
                }
                Some(Err(err)) => format!("Toolchain unknown: {err}"),
                None => String::new(),
            };
            panel.toolchain = Some(ToolchainLine {
                candidates: ide.toolchain_candidates(&project),
                selected: ide.selected_toolchain(&project).map(PathBuf::from),
                project,
                read_at: std::time::Instant::now(),
                text,
            });
        }
        if let Some(line) = &panel.toolchain {
            ui.horizontal(|ui| {
                if !line.text.is_empty() {
                    ui.weak(&line.text);
                }
                if line.candidates.is_empty() && line.selected.is_none() {
                    return;
                }
                let current = line.selected.as_ref().map_or_else(
                    || "Default".to_owned(),
                    |path| {
                        line.candidates
                            .iter()
                            .find(|c| &c.path == path)
                            .map_or_else(|| path.display().to_string(), |c| c.label.clone())
                    },
                );
                let label = ui.label("Use:");
                egui::ComboBox::from_id_salt("toolchain-select")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(line.selected.is_none(), "Default (from PATH)")
                            .clicked()
                        {
                            actions.push(TasksAction::SelectToolchain(line.project.clone(), None));
                        }
                        for candidate in &line.candidates {
                            let chosen = line.selected.as_ref() == Some(&candidate.path);
                            let response = ui
                                .add_enabled(
                                    candidate.problem.is_none(),
                                    egui::Button::selectable(chosen, &candidate.label),
                                )
                                .on_hover_text(candidate.path.display().to_string());
                            let response = match &candidate.problem {
                                Some(problem) => response.on_disabled_hover_text(problem),
                                None => response,
                            };
                            if response.clicked() {
                                actions.push(TasksAction::SelectToolchain(
                                    line.project.clone(),
                                    Some(candidate.path.clone()),
                                ));
                            }
                        }
                    })
                    .response
                    .labelled_by(label.id);
            });
        }
    }
    if configs.is_empty() {
        ui.weak(
            "No tasks yet. Projects offer tasks once their language support provides them; \
             add your own with + Command….",
        );
    }
    let Some(view) = panel.run.and_then(|r| runs.iter().find(|v| v.id == r)) else {
        return actions;
    };
    ui.horizontal(|ui| {
        if runs.len() > 1 {
            egui::ComboBox::from_id_salt("task-runs")
                .selected_text(format!("Run {}", view.id.0))
                .show_ui(ui, |ui| {
                    for run in runs.iter().rev() {
                        ui.selectable_value(
                            &mut panel.run,
                            Some(run.id),
                            format!(
                                "Run {}: {} - {}",
                                run.id.0,
                                run.label,
                                state_text(&run.state)
                            ),
                        );
                    }
                });
        }
        let duration = view
            .duration
            .map(|d| format!(" in {:.1} s", d.as_secs_f64()))
            .unwrap_or_default();
        ui.label(format!(
            "{}: {}{duration}",
            view.label,
            state_text(&view.state)
        ));
        ui.weak(format!("({})", view.provenance));
    });
    let passed = view
        .tests
        .iter()
        .filter(|t| t.result.outcome == TestOutcome::Passed)
        .count();
    let failed = view
        .tests
        .iter()
        .filter(|t| t.result.outcome == TestOutcome::Failed)
        .count();
    ui.horizontal(|ui| {
        ui.selectable_value(&mut panel.tab, TaskTab::Output, "Output");
        ui.selectable_value(&mut panel.tab, TaskTab::Errors, "Errors");
        ui.selectable_value(
            &mut panel.tab,
            TaskTab::Problems,
            format!("Problems ({})", view.problems.len()),
        );
        ui.selectable_value(
            &mut panel.tab,
            TaskTab::Tests,
            format!("Tests ({passed} passed, {failed} failed)"),
        );
    });
    ui.separator();
    match panel.tab {
        TaskTab::Output | TaskTab::Errors => {
            let stream = if panel.tab == TaskTab::Output {
                OutputStream::Stdout
            } else {
                OutputStream::Stderr
            };
            let text = ide.task_output(view.id, stream).unwrap_or_default();
            let shown = if text.len() > DRAWN_OUTPUT {
                let mut start = text.len() - DRAWN_OUTPUT;
                while !text.is_char_boundary(start) {
                    start += 1;
                }
                format!(
                    "[… showing the last {} KiB …]\n{}",
                    DRAWN_OUTPUT / 1024,
                    &text[start..]
                )
            } else {
                text
            };
            egui::ScrollArea::vertical()
                .id_salt(("task-output", panel.tab == TaskTab::Output))
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(shown).monospace())
                            .selectable(true)
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                });
        }
        TaskTab::Problems => {
            egui::ScrollArea::vertical()
                .id_salt("task-problems")
                .show(ui, |ui| {
                    if view.problems.is_empty() {
                        ui.weak("The tool reported no problems Sorite could read.");
                    }
                    for (i, p) in view.problems.iter().enumerate() {
                        let d = &p.diagnostic;
                        let severity = match d.severity {
                            TaskSeverity::Error => "error",
                            TaskSeverity::Warning => "warning",
                            TaskSeverity::Note => "note",
                        };
                        let text = format!(
                            "{severity} {}:{}{}  {}",
                            d.path.display(),
                            d.line,
                            d.column.map(|c| format!(":{c}")).unwrap_or_default(),
                            d.message
                        );
                        if p.location.is_some() {
                            if ui.selectable_label(false, text).clicked() {
                                actions.push(TasksAction::OpenProblem(view.id, i));
                            }
                        } else {
                            ui.label(text).on_hover_text("Outside the open folder");
                        }
                    }
                    for line in &view.malformed {
                        ui.weak(format!("unreadable: {line}"));
                    }
                    if view.dropped_items > 0 {
                        ui.weak(format!("{} more results were not kept", view.dropped_items));
                    }
                });
        }
        TaskTab::Tests => {
            egui::ScrollArea::vertical()
                .id_salt("task-tests")
                .show(ui, |ui| {
                    if view.tests.is_empty() {
                        ui.weak("No test results were reported.");
                    }
                    for (i, t) in view.tests.iter().enumerate() {
                        let outcome = match t.result.outcome {
                            TestOutcome::Passed => "PASS",
                            TestOutcome::Failed => "FAIL",
                            TestOutcome::Skipped => "SKIP",
                        };
                        let text = format!(
                            "{outcome} {}{}",
                            t.result.name,
                            t.result
                                .message
                                .as_deref()
                                .map(|m| format!("  {m}"))
                                .unwrap_or_default()
                        );
                        if t.location.is_some() {
                            if ui.selectable_label(false, text).clicked() {
                                actions.push(TasksAction::OpenTest(view.id, i));
                            }
                        } else {
                            ui.label(text);
                        }
                    }
                });
        }
    }
    actions
}

// ---- task editor ---------------------------------------------------------------

/// A task being edited. Arguments are one per line, passed exactly as
/// written (no shell quoting or expansion).
#[derive(Debug, Clone)]
pub struct TaskDraft {
    pub id: Option<TaskId>,
    pub provider: bool,
    pub label: String,
    pub action: TaskAction,
    pub program: String,
    pub args: String,
    pub cwd: String,
    pub env: Vec<(String, String, bool)>,
    pub error: Option<String>,
}

impl TaskDraft {
    pub fn new_custom() -> Self {
        Self {
            id: None,
            provider: false,
            label: String::new(),
            action: TaskAction::Run,
            program: String::new(),
            args: String::new(),
            cwd: String::new(),
            env: Vec::new(),
            error: None,
        }
    }

    pub fn from_config(config: &TaskConfig) -> Self {
        let (provider, program, args) = match &config.command {
            TaskCommand::Custom { program, args } => (false, program.clone(), args.join("\n")),
            TaskCommand::Provider { provider, .. } => (
                true,
                format!("provided by {provider}"),
                config.extra_args.join("\n"),
            ),
        };
        Self {
            id: Some(config.id.clone()),
            provider,
            label: config.label.clone(),
            action: config.action,
            program,
            args,
            cwd: config
                .cwd
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            env: config
                .env
                .iter()
                .map(|e| (e.name.clone(), e.value.clone(), e.secret))
                .collect(),
            error: None,
        }
    }

    /// The configuration to save, on top of `base` for an existing task.
    pub fn to_config(&self, base: Option<&TaskConfig>) -> TaskConfig {
        let args: Vec<String> = if self.args.is_empty() {
            Vec::new()
        } else {
            self.args.lines().map(str::to_owned).collect()
        };
        let mut config = base.cloned().unwrap_or_else(|| {
            TaskConfig::custom(self.label.clone(), self.action, self.program.clone())
        });
        config.label = self.label.trim().to_owned();
        if self.provider {
            config.extra_args = args;
        } else {
            config.action = self.action;
            config.command = TaskCommand::Custom {
                program: self.program.trim().to_owned(),
                args,
            };
        }
        config.cwd = (!self.cwd.trim().is_empty()).then(|| PathBuf::from(self.cwd.trim()));
        config.env = self
            .env
            .iter()
            .filter(|(name, ..)| !name.trim().is_empty())
            .map(|(name, value, secret)| EnvOverride {
                name: name.trim().to_owned(),
                value: value.clone(),
                secret: *secret,
            })
            .collect();
        config
    }
}

pub enum DraftAction {
    None,
    Save,
    Delete,
    Cancel,
}

pub fn task_editor(ui: &mut egui::Ui, draft: &mut TaskDraft) -> DraftAction {
    let mut action = DraftAction::None;
    ui.heading(if draft.id.is_some() {
        "Edit Task"
    } else {
        "New Command"
    });
    egui::Grid::new("task-editor")
        .num_columns(2)
        .show(ui, |ui| {
            let label = ui.label("Name:");
            ui.text_edit_singleline(&mut draft.label)
                .labelled_by(label.id);
            ui.end_row();
            let label = ui.label("Kind:");
            if draft.provider {
                ui.label(draft.action.label());
            } else {
                egui::ComboBox::from_id_salt("task-kind")
                    .selected_text(draft.action.label())
                    .show_ui(ui, |ui| {
                        for action in TaskAction::ALL {
                            ui.selectable_value(&mut draft.action, action, action.label());
                        }
                    })
                    .response
                    .labelled_by(label.id);
            }
            ui.end_row();
            let label = ui.label("Program:");
            if draft.provider {
                ui.label(&draft.program);
            } else {
                ui.add(
                    egui::TextEdit::singleline(&mut draft.program)
                        .hint_text("a name on PATH, or a path")
                        .desired_width(380.0),
                )
                .labelled_by(label.id);
            }
            ui.end_row();
            let label = ui.label(if draft.provider {
                "Extra arguments\n(one per line):"
            } else {
                "Arguments\n(one per line):"
            });
            ui.add(
                egui::TextEdit::multiline(&mut draft.args)
                    .desired_rows(3)
                    .desired_width(380.0)
                    .font(egui::TextStyle::Monospace),
            )
            .labelled_by(label.id);
            ui.end_row();
            let label = ui.label("Folder:");
            ui.add(
                egui::TextEdit::singleline(&mut draft.cwd)
                    .hint_text("relative to the workspace (empty: default)")
                    .desired_width(380.0),
            )
            .labelled_by(label.id);
            ui.end_row();
        });
    ui.label("Environment:");
    let mut remove = None;
    for (i, (name, value, secret)) in draft.env.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            named(
                ui.add(
                    egui::TextEdit::singleline(name)
                        .desired_width(140.0)
                        .hint_text("NAME"),
                ),
                &format!("Variable {} name", i + 1),
            );
            named(
                ui.add(
                    egui::TextEdit::singleline(value)
                        .desired_width(200.0)
                        .password(*secret)
                        .hint_text("value"),
                ),
                &format!("Variable {} value", i + 1),
            );
            ui.checkbox(secret, "Secret");
            if ui.small_button("×").on_hover_text("Remove").clicked() {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        draft.env.remove(i);
    }
    if ui.small_button("+ Variable").clicked() {
        draft.env.push((String::new(), String::new(), false));
    }
    ui.weak("Arguments are passed exactly as written; nothing is run through a shell. Secret values are hidden here and never logged or shared.");
    if let Some(error) = &draft.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    ui.horizontal(|ui| {
        if ui.button("Save").clicked() {
            action = DraftAction::Save;
        }
        if draft.id.is_some() && !draft.provider && ui.button("Delete").clicked() {
            action = DraftAction::Delete;
        }
        if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
            action = DraftAction::Cancel;
        }
    });
    action
}

// ---- terminal ------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct TerminalPanel {
    pub open: bool,
    pub active: Option<TerminalId>,
    /// The terminal had keyboard focus last frame (app shortcuts that are
    /// plain Ctrl+letter then go to the terminal).
    pub focused: bool,
    pub error: Option<String>,
}

pub enum TerminalAction {
    New,
    Close(TerminalId),
    Hide,
}

pub fn terminal_panel(
    ui: &mut egui::Ui,
    ide: &Ide,
    panel: &mut TerminalPanel,
) -> Vec<TerminalAction> {
    let mut actions = Vec::new();
    let terminals = ide.terminals();
    if panel
        .active
        .is_none_or(|a| terminals.iter().all(|(t, _)| *t != a))
    {
        panel.active = terminals.last().map(|(t, _)| *t);
    }
    ui.horizontal(|ui| {
        ui.strong("Terminal");
        for (id, name) in &terminals {
            let exited = ide.terminal(*id).and_then(|t| t.exit()).is_some();
            let text = if exited {
                format!("{name} (exited)")
            } else {
                name.clone()
            };
            ui.selectable_value(&mut panel.active, Some(*id), text);
        }
        if ui.small_button("+").on_hover_text("New Terminal").clicked() {
            actions.push(TerminalAction::New);
        }
        if let Some(active) = panel.active
            && ui
                .small_button("Kill")
                .on_hover_text("Close this terminal")
                .clicked()
        {
            actions.push(TerminalAction::Close(active));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("×").on_hover_text("Hide").clicked() {
                actions.push(TerminalAction::Hide);
            }
        });
    });
    if let Some(error) = &panel.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    let Some(id) = panel.active else {
        panel.focused = false;
        if terminals.is_empty() {
            ui.weak("No terminal. Press + to open your shell in this folder.");
        }
        return actions;
    };
    let Some(term) = ide.terminal(id) else {
        return actions;
    };
    let name = terminals
        .iter()
        .find(|(t, _)| *t == id)
        .map_or("terminal", |(_, n)| n.as_str());
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let (cell_w, cell_h) = ui.fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
    let available = ui.available_size();
    let cols = ((available.x / cell_w).floor() as u16).max(10);
    let rows = ((available.y / cell_h).floor() as u16).max(2);
    term.resize(rows, cols);
    let snapshot = term.snapshot();
    let (rect, response) = ui.allocate_exact_size(available, egui::Sense::click());
    let response = named(response, &format!("Terminal: {name}"));
    if response.clicked() {
        response.request_focus();
    }
    let has_focus = response.has_focus();
    panel.focused = has_focus;
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, ui.visuals().extreme_bg_color);
    let color = ui.visuals().text_color();
    for (row, text) in snapshot.rows.iter().enumerate() {
        painter.text(
            rect.min + egui::vec2(0.0, row as f32 * cell_h),
            egui::Align2::LEFT_TOP,
            text,
            font.clone(),
            color,
        );
    }
    if snapshot.cursor_visible {
        let (r, c) = snapshot.cursor;
        let at = rect.min + egui::vec2(c as f32 * cell_w, r as f32 * cell_h);
        let cursor = egui::Rect::from_min_size(at, egui::vec2(cell_w, cell_h));
        if has_focus {
            painter.rect_filled(cursor, 0.0, color.gamma_multiply(0.5));
        } else {
            painter.rect_stroke(
                cursor,
                0.0,
                egui::Stroke::new(1.0, color),
                egui::StrokeKind::Inside,
            );
        }
    }
    if let Some(exit) = term.exit() {
        ui.weak(format!(
            "{} (exit code {})",
            if exit.killed { "Closed" } else { "Exited" },
            exit.code
        ));
    }
    if response.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll.abs() >= cell_h {
            term.scroll((scroll / cell_h) as isize);
        }
    }
    if has_focus {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
        let events = ui.input(|i| i.events.clone());
        let mut result = Ok(());
        for event in events {
            let bytes: Option<Vec<u8>> = match &event {
                Event::Text(text) => Some(text.as_bytes().to_vec()),
                Event::Paste(text) => {
                    result = result.and(term.paste(text));
                    None
                }
                // Elsewhere egui turns Ctrl+C/X into copy and cut; in a
                // terminal they are the interrupt and ^X. (On macOS those
                // events come from Cmd, and Ctrl+C arrives as a key.)
                Event::Copy if !cfg!(target_os = "macos") => Some(vec![3]),
                Event::Cut if !cfg!(target_os = "macos") => Some(vec![0x18]),
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if !(modifiers.command && matches!(key, Key::C | Key::X | Key::V)) => {
                    term_key(*key).and_then(|k| {
                        key_bytes(
                            k,
                            modifiers.ctrl,
                            modifiers.alt,
                            modifiers.shift,
                            snapshot.application_cursor,
                        )
                    })
                }
                _ => None,
            };
            if let Some(bytes) = bytes {
                if snapshot.scrolled_back > 0 {
                    term.scroll(-(snapshot.scrolled_back as isize));
                }
                result = result.and(term.write(&bytes));
            }
        }
        panel.error = result.err().map(|e| e.to_string());
    }
    actions
}

fn term_key(key: Key) -> Option<TermKey> {
    Some(match key {
        Key::Enter => TermKey::Enter,
        Key::Backspace => TermKey::Backspace,
        Key::Tab => TermKey::Tab,
        Key::Escape => TermKey::Escape,
        Key::ArrowUp => TermKey::Up,
        Key::ArrowDown => TermKey::Down,
        Key::ArrowLeft => TermKey::Left,
        Key::ArrowRight => TermKey::Right,
        Key::Home => TermKey::Home,
        Key::End => TermKey::End,
        Key::PageUp => TermKey::PageUp,
        Key::PageDown => TermKey::PageDown,
        Key::Insert => TermKey::Insert,
        Key::Delete => TermKey::Delete,
        Key::F1 => TermKey::F(1),
        Key::F2 => TermKey::F(2),
        Key::F3 => TermKey::F(3),
        Key::F4 => TermKey::F(4),
        Key::F5 => TermKey::F(5),
        Key::F6 => TermKey::F(6),
        Key::F7 => TermKey::F(7),
        Key::F8 => TermKey::F(8),
        Key::F9 => TermKey::F(9),
        Key::F10 => TermKey::F(10),
        Key::F11 => TermKey::F(11),
        Key::F12 => TermKey::F(12),
        other => {
            let name = other.name();
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_alphanumeric() => TermKey::Char(c),
                _ => match other {
                    Key::OpenBracket => TermKey::Char('['),
                    Key::CloseBracket => TermKey::Char(']'),
                    Key::Backslash => TermKey::Char('\\'),
                    Key::Slash => TermKey::Char('/'),
                    Key::Space => TermKey::Char(' '),
                    _ => return None,
                },
            }
        }
    })
}
