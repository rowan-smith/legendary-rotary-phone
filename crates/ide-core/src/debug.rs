//! Debugging: breakpoints the user sets, and at most one debug session
//! (an `ide_debug::Session`) owned by the core.
//!
//! No adapter starts until the user asks; starting needs workspace
//! execution trust, and revoking it ends the session. Which adapter runs,
//! with which arguments, is the language provider's decision
//! ([`LaunchPlan`]). Attaching to a running process is refused for now.
//!
//! At launch the core records what the program was built from: a content
//! hash of the project's source files (in the background, bounded) and,
//! for compiled programs, the executable's modification time. A stop in a
//! file that changed since then is reported, so the source shown is not
//! taken for the code that runs ([`SourceMatch`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use ide_debug::{AdapterCommand, LaunchSpec, RequestKind, SessionEvent};
pub use ide_debug::{
    Breakpoint, Children, ConsoleLine, ExceptionInfo, Frame, Limits as DebugLimits, Scope,
    Session as DebugSession, SessionState, StopInfo, StopSnapshot, Thread, Variable, Watch,
    WatchResult,
};
use ide_languages::provider::{DebugRequest, LaunchPlan};
use ide_process::{Owner, Supervisor};

use super::{Authorization, Ide, IdeEvent, Notice};
use crate::trust::Permission;
use ide_text::Utf16Position;

/// Files hashed at launch, and the largest one.
const MAX_HASHED_FILES: usize = 5_000;
const MAX_HASHED_LEN: usize = 4 * 1024 * 1024;
const MAX_HASH_DEPTH: usize = 12;
/// Folders never hashed (build output, environments, dependencies).
const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "target",
    "bin",
    "obj",
    "node_modules",
    ".venv",
    "venv",
    "env",
    "__pycache__",
];

/// Whether the source shown for a stop is what was running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceMatch {
    /// Same content as at launch (and, for a built program, not edited
    /// after it was built).
    Verified,
    /// Changed since launch or since the build: debugging works, but the
    /// lines shown may not be the code that runs.
    Changed(String),
    /// Not known (outside the project, too large, or still being read).
    Unknown,
}

#[derive(Debug, Default)]
pub(crate) struct Evidence {
    /// Content hashes at launch, filled by a background thread.
    pub(crate) hashes: HashMap<PathBuf, u64>,
    pub(crate) done: bool,
}

#[derive(Debug)]
pub(crate) struct Active {
    pub(crate) id: u64,
    label: String,
    pub(crate) session: DebugSession,
    authorization: Authorization,
    /// Modification time of a built program at launch.
    pub(crate) built: Option<SystemTime>,
    pub(crate) evidence: Arc<Mutex<Evidence>>,
    /// The plan's `adapterID`, which says how values are rendered.
    pub(crate) adapter_id: String,
    /// The provider says listing locals runs no program code.
    pub(crate) locals_without_side_effects: bool,
}

/// The core's debugger state.
#[derive(Debug)]
pub(crate) struct DebugState {
    supervisor: Supervisor,
    limits: DebugLimits,
    breakpoints: BTreeMap<PathBuf, BTreeSet<u32>>,
    pub(crate) active: Option<Active>,
    next_id: u64,
    /// The selected frame's position (path, 1-based line).
    position: Option<(PathBuf, u32)>,
}

impl DebugState {
    pub(crate) fn new(limits: DebugLimits) -> Self {
        Self {
            supervisor: Supervisor::new(),
            limits,
            breakpoints: BTreeMap::new(),
            active: None,
            next_id: 1,
            position: None,
        }
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.active.as_ref().and_then(|a| a.session.next_deadline())
    }

    pub(crate) fn shutdown(&mut self) {
        if let Some(active) = &mut self.active {
            active.session.kill();
        }
        self.active = None;
        self.position = None;
        self.supervisor
            .shutdown(std::time::Duration::from_millis(500));
    }
}

pub(crate) fn content_hash(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Hash the project's source files (by extension) in the background.
fn record_sources(
    root: PathBuf,
    extensions: Vec<String>,
    evidence: Arc<Mutex<Evidence>>,
    waker: Arc<dyn Fn() + Send + Sync>,
) {
    let spawned = std::thread::Builder::new()
        .name("debug-sources".into())
        .spawn(move || {
            let mut hashes = HashMap::new();
            let mut stack = vec![(root, 0usize)];
            while let Some((dir, depth)) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if hashes.len() >= MAX_HASHED_FILES {
                        break;
                    }
                    let Ok(kind) = entry.file_type() else {
                        continue;
                    };
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if kind.is_dir() {
                        if depth < MAX_HASH_DEPTH && !SKIPPED_DIRS.contains(&name.as_str()) {
                            stack.push((path, depth + 1));
                        }
                    } else if kind.is_file()
                        && path
                            .extension()
                            .is_some_and(|e| extensions.iter().any(|x| e.eq_ignore_ascii_case(x)))
                        && let Ok((bytes, _)) = crate::fsio::read_bounded(&path, MAX_HASHED_LEN)
                    {
                        hashes.insert(path, content_hash(&bytes));
                    }
                }
            }
            {
                let mut evidence = evidence.lock().unwrap_or_else(|p| p.into_inner());
                evidence.hashes = hashes;
                evidence.done = true;
            }
            // Prediction waits for this.
            waker();
        });
    if let Err(err) = spawned {
        log::warn!("could not record debug sources: {err}");
    }
}

impl Ide {
    // ---- breakpoints ---------------------------------------------------

    /// Breakpoints by file (1-based lines).
    pub fn breakpoints(&self) -> &BTreeMap<PathBuf, BTreeSet<u32>> {
        &self.debug.breakpoints
    }

    /// The adapter's view of a breakpoint in the running session.
    pub fn breakpoint_status(&self, path: &Path, line: u32) -> Option<&Breakpoint> {
        self.debug
            .active
            .as_ref()?
            .session
            .breakpoints()
            .get(path)?
            .iter()
            .find(|b| b.line == line)
    }

    /// Set or clear a breakpoint (1-based line). A running session gets
    /// the file's new set at once.
    pub fn toggle_breakpoint(&mut self, path: &Path, line: u32) -> Result<bool, String> {
        if line == 0 {
            return Err("lines start at 1".into());
        }
        let lines = self.debug.breakpoints.entry(path.to_owned()).or_default();
        let set = if lines.remove(&line) {
            false
        } else {
            if lines.len() >= self.debug.limits.max_breakpoints_per_source {
                return Err("too many breakpoints in this file".into());
            }
            lines.insert(line);
            true
        };
        let lines: Vec<u32> = lines.iter().copied().collect();
        if lines.is_empty() {
            self.debug.breakpoints.remove(path);
        }
        if let Some(active) = &mut self.debug.active
            && active.session.state().is_live()
        {
            active
                .session
                .set_breakpoints(path, &lines)
                .map_err(|e| e.to_string())?;
        }
        Ok(set)
    }

    // ---- sessions -------------------------------------------------------

    /// Start debugging with a provider's plan. Needs execution trust; ends
    /// any earlier session.
    pub fn start_debugging(&mut self, plan: LaunchPlan, label: &str) -> Result<u64, String> {
        let authorization = self.authorize(Permission::WorkspaceExecution)?;
        // The debuggee and adapter run at the plan's folders; a program
        // inside the workspace must not come from a restricted folder.
        let check = self
            .scope_check(Permission::WorkspaceExecution)
            .ok_or("no workspace is open")?;
        for scope in [&plan.cwd, &plan.adapter.cwd] {
            if scope.starts_with(&authorization.root) {
                check.allows_scope(scope)?;
            }
        }
        if let DebugRequest::Launch { program, .. } = &plan.request
            && program.starts_with(&authorization.root)
        {
            check.allows_path(program)?;
        }
        let built = match &plan.request {
            DebugRequest::Attach { .. } => {
                return Err("attaching to a running process is not supported yet".into());
            }
            DebugRequest::Launch { program, .. } => {
                // A program inside the project that is not a source file is
                // a build output: remember when it was built.
                std::fs::metadata(program).and_then(|m| m.modified()).ok()
            }
        };
        if let Some(mut old) = self.debug.active.take() {
            old.session.kill();
        }
        self.debug.position = None;
        let id = self.debug.next_id;
        self.debug.next_id += 1;
        let spec = LaunchSpec {
            adapter: AdapterCommand {
                program: plan.adapter.program.clone(),
                args: plan.adapter.args.clone(),
                cwd: plan.adapter.cwd.clone(),
                env: plan.adapter.env.clone().into_iter().collect(),
            },
            adapter_id: plan.adapter_id.clone(),
            request: RequestKind::Launch,
            arguments: plan.arguments.clone(),
        };
        let breakpoints: BTreeMap<PathBuf, Vec<u32>> = self
            .debug
            .breakpoints
            .iter()
            .map(|(path, lines)| (path.clone(), lines.iter().copied().collect()))
            .collect();
        let waker = Arc::clone(&self.waker);
        let session = DebugSession::start(
            &spec,
            Owner {
                workspace: authorization.root.clone(),
                provider: format!("debug:{}", plan.adapter_id),
                operation: id,
            },
            &self.debug.supervisor,
            self.debug.limits.clone(),
            Some(waker),
            &breakpoints,
        )
        .map_err(|e| match e {
            ide_debug::SessionError::Connection(ide_debug::connection::ConnectionError::Spawn(
                ide_process::SpawnError::NotFound { program },
            )) => format!("the debug adapter `{program}` was not found"),
            other => other.to_string(),
        })?;
        // What the program was built from, for checking stops later.
        let evidence = Arc::new(Mutex::new(Evidence::default()));
        let program = match &plan.request {
            DebugRequest::Launch { program, .. } => program.clone(),
            DebugRequest::Attach { .. } => unreachable!(),
        };
        // The deepest discovered project containing the program, else the
        // whole folder with the program's language.
        let (root, language) = match &self.projects {
            super::ProjectsState::Ready(report) => report
                .projects
                .iter()
                .filter(|p| program.starts_with(&p.root))
                .max_by_key(|p| p.root.components().count())
                .map(|p| (p.root.clone(), p.language.clone())),
            _ => None,
        }
        .unwrap_or_else(|| {
            (
                authorization.root.clone(),
                self.languages.detect(&program).id.clone(),
            )
        });
        let extensions = self
            .languages
            .get(&language)
            .map(|l| l.extensions.clone())
            .unwrap_or_default();
        record_sources(
            root,
            extensions,
            Arc::clone(&evidence),
            Arc::clone(&self.waker),
        );
        self.debug.active = Some(Active {
            id,
            label: label.to_owned(),
            session,
            authorization,
            built: built.filter(|_| {
                !program
                    .extension()
                    .is_some_and(|e| ["py", "pyw"].iter().any(|x| e.eq_ignore_ascii_case(x)))
            }),
            evidence,
            adapter_id: plan.adapter_id.clone(),
            locals_without_side_effects: plan.locals_without_side_effects,
        });
        self.prediction
            .invalidate(super::prediction::PredictionView::Hidden);
        Ok(id)
    }

    /// Debug a source program (for example a Python file) of a project.
    pub fn debug_program(&mut self, project: &str, program: &Path) -> Result<u64, String> {
        let plan = self.debug_launch_plan_for_program(project, program, Vec::new())?;
        let label = program
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.start_debugging(plan, &label)
    }

    /// Debug an executable a task run reported building.
    pub fn debug_artifact(
        &mut self,
        run: super::tasks::RunId,
        target: &str,
    ) -> Result<u64, String> {
        let plan = self.debug_launch_plan(run, target, Vec::new())?;
        self.start_debugging(plan, target)
    }

    /// The current session (running, paused or just ended).
    pub fn debug_session(&self) -> Option<&DebugSession> {
        self.debug.active.as_ref().map(|a| &a.session)
    }

    /// The current session's id and label.
    pub fn debug_label(&self) -> Option<(u64, &str)> {
        self.debug.active.as_ref().map(|a| (a.id, a.label.as_str()))
    }

    /// The selected frame's position, for highlighting (1-based line).
    pub fn debug_position(&self) -> Option<(&Path, u32)> {
        self.debug
            .position
            .as_ref()
            .map(|(path, line)| (path.as_path(), *line))
    }

    fn with_session<T>(
        &mut self,
        f: impl FnOnce(&mut DebugSession) -> Result<T, ide_debug::SessionError>,
    ) -> Result<T, String> {
        let active = self.debug.active.as_ref().ok_or("no debug session")?;
        if !self.is_authorized(&active.authorization) {
            return Err("this folder is no longer trusted".into());
        }
        let active = self.debug.active.as_mut().expect("checked");
        f(&mut active.session).map_err(|e| e.to_string())
    }

    pub fn debug_continue(&mut self) -> Result<(), String> {
        self.with_session(DebugSession::continue_)?;
        self.debug.position = None;
        self.prediction
            .invalidate(super::prediction::PredictionView::Hidden);
        Ok(())
    }
    pub fn debug_step_over(&mut self) -> Result<(), String> {
        self.with_session(DebugSession::step_over)?;
        self.debug.position = None;
        self.prediction
            .invalidate(super::prediction::PredictionView::Hidden);
        Ok(())
    }
    pub fn debug_step_in(&mut self) -> Result<(), String> {
        self.with_session(DebugSession::step_in)?;
        self.debug.position = None;
        self.prediction
            .invalidate(super::prediction::PredictionView::Hidden);
        Ok(())
    }
    pub fn debug_step_out(&mut self) -> Result<(), String> {
        self.with_session(DebugSession::step_out)?;
        self.debug.position = None;
        self.prediction
            .invalidate(super::prediction::PredictionView::Hidden);
        Ok(())
    }
    pub fn debug_pause(&mut self) -> Result<(), String> {
        self.with_session(DebugSession::pause)
    }
    pub fn debug_load_more_frames(&mut self) -> Result<(), String> {
        self.with_session(DebugSession::load_more_frames)
    }
    pub fn debug_expand(&mut self, reference: i64) -> Result<(), String> {
        self.with_session(|s| s.expand(reference))
    }
    pub fn debug_collapse(&mut self, reference: i64) {
        if let Some(active) = &mut self.debug.active {
            active.session.collapse(reference);
        }
    }
    pub fn debug_add_watch(&mut self, expression: &str) -> Result<u64, String> {
        self.with_session(|s| s.add_watch(expression))
    }
    pub fn debug_remove_watch(&mut self, id: u64) {
        if let Some(active) = &mut self.debug.active {
            active.session.remove_watch(id);
        }
    }
    /// Evaluate a watch expression now. It may run the program's code.
    pub fn debug_evaluate_watch(&mut self, id: u64) -> Result<(), String> {
        self.with_session(|s| s.evaluate_watch(id))
    }

    /// Show another frame; the editor goes to its source.
    pub fn debug_select_frame(&mut self, frame: i64) -> Result<Vec<IdeEvent>, String> {
        let session_events = self.with_session(|s| s.select_frame(frame))?;
        let mut events = Vec::new();
        self.debug_events(session_events, &mut events);
        // Another frame is another context: never show the old one's.
        self.prediction_tick();
        Ok(events)
    }

    /// End the session (the program too).
    pub fn debug_stop(&mut self) {
        if let Some(active) = &mut self.debug.active {
            active.session.stop();
        }
        self.prediction
            .invalidate(super::prediction::PredictionView::Hidden);
    }

    /// Kill the session at once (trust revoked, folder closed).
    pub(crate) fn debug_kill(&mut self, why: &str) {
        if let Some(active) = &mut self.debug.active
            && active.session.state().is_live()
        {
            active.session.kill();
            self.notices
                .push(Notice::Warning(format!("Debugging stopped: {why}")));
        }
        self.debug.position = None;
        self.prediction
            .invalidate(super::prediction::PredictionView::Hidden);
    }

    /// Whether the selected frame's source is what was running.
    pub fn debug_source_match(&self, path: &Path) -> SourceMatch {
        let Some(active) = &self.debug.active else {
            return SourceMatch::Unknown;
        };
        if self
            .documents
            .values()
            .any(|d| d.path == path && d.is_dirty())
        {
            return SourceMatch::Changed("the file has unsaved edits".into());
        }
        let evidence = active.evidence.lock().unwrap_or_else(|p| p.into_inner());
        if !evidence.done {
            return SourceMatch::Unknown;
        }
        let Some(recorded) = evidence.hashes.get(path) else {
            return SourceMatch::Unknown;
        };
        let Ok((bytes, _)) = crate::fsio::read_bounded(path, MAX_HASHED_LEN) else {
            return SourceMatch::Changed("the file is gone or can no longer be read".into());
        };
        if content_hash(&bytes) != *recorded {
            return SourceMatch::Changed("the file changed after debugging started".into());
        }
        if let Some(built) = active.built
            && std::fs::metadata(path)
                .and_then(|m| m.modified())
                .is_ok_and(|modified| modified > built)
        {
            return SourceMatch::Changed("the file changed after the program was built".into());
        }
        SourceMatch::Verified
    }

    /// What was observed in the current stop, with whether its top frame's
    /// source is verified. Read-only; it never asks the adapter anything.
    pub fn debug_snapshot(&self) -> Option<(StopSnapshot, SourceMatch)> {
        let snapshot = self.debug.active.as_ref()?.session.snapshot()?;
        let source = snapshot
            .frames
            .iter()
            .find(|f| Some(f.id) == snapshot.selected_frame)
            .and_then(|f| f.path.as_deref())
            .map_or(SourceMatch::Unknown, |p| self.debug_source_match(p));
        Some((snapshot, source))
    }

    // ---- polling ----------------------------------------------------------

    pub(crate) fn debug_tick(&mut self, now: Instant, events: &mut Vec<IdeEvent>) {
        if let Some(active) = &mut self.debug.active {
            let session_events = active.session.poll(now);
            self.debug_events(session_events, events);
        }
        if self.prediction_tick() && !events.contains(&IdeEvent::Changed) {
            events.push(IdeEvent::Changed);
        }
    }

    fn debug_events(&mut self, session_events: Vec<SessionEvent>, events: &mut Vec<IdeEvent>) {
        for event in session_events {
            match event {
                SessionEvent::Changed => {
                    if !events.contains(&IdeEvent::Changed) {
                        events.push(IdeEvent::Changed);
                    }
                    let paused = self
                        .debug
                        .active
                        .as_ref()
                        .is_some_and(|a| *a.session.state() == SessionState::Stopped);
                    if !paused {
                        self.debug.position = None;
                    }
                }
                SessionEvent::Location { path, line, column } => {
                    self.debug.position = Some((path.clone(), line));
                    if path.is_file() {
                        let position = Utf16Position {
                            line: line.saturating_sub(1),
                            character: column.saturating_sub(1),
                        };
                        self.go_to_path(&path, position, events);
                    }
                }
                SessionEvent::Ended => {
                    self.debug.position = None;
                    events.push(IdeEvent::Notice(Notice::Info("Debugging ended.".into())));
                }
                SessionEvent::Failed(message) => {
                    self.debug.position = None;
                    events.push(IdeEvent::Notice(Notice::Error(format!(
                        "Debugging failed: {message}"
                    ))));
                }
            }
        }
    }
}
