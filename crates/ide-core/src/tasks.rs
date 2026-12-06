//! Task execution: build, check, restore, run and test commands under the
//! process supervisor.
//!
//! A task comes from a language provider (discovered with the project) or
//! is a custom command the user configured. Either way it is an executable
//! and an argument vector; nothing goes through a shell. Running needs
//! workspace execution trust, which is checked when the task is queued and
//! again just before the process starts; revoking trust cancels everything.
//!
//! Output is read on background threads into two bounded byte rings
//! (stdout and stderr) with a marker for what was dropped. The provider's
//! [`OutputParser`] turns lines into diagnostics and test results; nothing
//! is inferred from the exit code.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fmt;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ide_languages::provider::{
    BuildArtifact, CancelToken, DebugConfig, DebugRequest, LanguageProvider, LaunchPlan,
    OutputParser, OutputStream, ParsedItem, ProjectDescriptor, ProviderId, ProviderRole, RawOutput,
    TaskAction, TaskDescriptor, TaskDiagnostic, TaskPlan, TaskSeverity, TestOutcome, TestResult,
    ToolchainRequest, ToolchainStatus, find_on_path,
};
use ide_process::{ErrorMode, ExitReason, Input, OutputMode, Owner, ProcessSpec, Supervisor};

use super::{Ide, IdeEvent, Notice, ProjectsState};
use crate::text::Utf16Position;
use crate::trust::Permission;

/// Bounds of task execution. Tests inject small values.
#[derive(Debug, Clone)]
pub struct TaskLimits {
    /// Tasks running at once; more wait in the queue.
    pub max_running: usize,
    /// Tasks waiting; more are refused.
    pub max_queued: usize,
    /// Bytes kept per output stream (the newest).
    pub output_bytes: usize,
    /// Longer lines are cut before parsing.
    pub max_line_bytes: usize,
    /// Diagnostics and test results kept per run.
    pub max_items: usize,
    /// Finished runs kept for display.
    pub history: usize,
    /// How long a cancelled task may take to stop before it is killed.
    pub cancel_grace: Duration,
    /// Environment overrides per task.
    pub max_env: usize,
}

impl Default for TaskLimits {
    fn default() -> Self {
        Self {
            max_running: 2,
            max_queued: 8,
            output_bytes: 1 << 20,
            max_line_bytes: 8 * 1024,
            max_items: 2_000,
            history: 20,
            cancel_grace: Duration::from_secs(2),
            max_env: 64,
        }
    }
}

/// Build artifacts kept per run.
const MAX_ARTIFACTS: usize = 100;

/// Stable identity of a task configuration within a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId(pub String);

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One run of a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RunId(pub u64);

/// Where the command comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskCommand {
    /// Resolved by the provider when the task starts.
    Provider {
        provider: ProviderId,
        project: String,
        task: String,
    },
    /// A command the user configured: a program (a name looked up on
    /// `PATH`, or a path) and its arguments.
    Custom { program: String, args: Vec<String> },
}

/// An environment variable set for a task. Values marked secret are masked
/// in the UI and never logged or shared.
#[derive(Clone, PartialEq, Eq)]
pub struct EnvOverride {
    pub name: String,
    pub value: String,
    pub secret: bool,
}

impl fmt::Debug for EnvOverride {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvOverride")
            .field("name", &self.name)
            .field("value", &if self.secret { "***" } else { &self.value })
            .field("secret", &self.secret)
            .finish()
    }
}

/// A runnable task and the user's adjustments to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskConfig {
    pub id: TaskId,
    pub label: String,
    pub action: TaskAction,
    /// [`ProjectDescriptor::id`], for provider tasks.
    pub project: Option<String>,
    pub target: Option<String>,
    pub command: TaskCommand,
    /// Added after the provider's arguments (provider tasks only; a custom
    /// command has its own arguments).
    pub extra_args: Vec<String>,
    /// Working directory relative to the workspace root; `None` uses the
    /// provider's (or the root, for custom tasks).
    pub cwd: Option<PathBuf>,
    pub env: Vec<EnvOverride>,
}

impl TaskConfig {
    /// A custom command with no arguments, run in the workspace root.
    pub fn custom(
        label: impl Into<String>,
        action: TaskAction,
        program: impl Into<String>,
    ) -> Self {
        Self {
            id: TaskId(String::new()),
            label: label.into(),
            action,
            project: None,
            target: None,
            command: TaskCommand::Custom {
                program: program.into(),
                args: Vec::new(),
            },
            extra_args: Vec::new(),
            cwd: None,
            env: Vec::new(),
        }
    }

    pub fn is_custom(&self) -> bool {
        matches!(self.command, TaskCommand::Custom { .. })
    }

    fn from_descriptor(task: &TaskDescriptor) -> Self {
        Self {
            id: TaskId(format!("{}#{}#{}", task.provider, task.project, task.id)),
            label: task.label.clone(),
            action: task.action,
            project: Some(task.project.clone()),
            target: task.target.clone(),
            command: TaskCommand::Provider {
                provider: task.provider.clone(),
                project: task.project.clone(),
                task: task.id.clone(),
            },
            extra_args: Vec::new(),
            cwd: None,
            env: Vec::new(),
        }
    }
}

/// Where a run is in its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunState {
    Queued,
    /// Being resolved, checked and started.
    Starting,
    Running,
    /// Asked to stop; killed after the grace period.
    Cancelling,
    Exited {
        code: Option<i32>,
        success: bool,
        /// e.g. "exit code 1" or "signal 9".
        status: String,
    },
    Cancelled,
    /// Never started, or lost: the reason.
    Failed(String),
}

impl RunState {
    /// The run ended (exited, failed to start or was stopped).
    pub fn is_finished(&self) -> bool {
        !self.is_active()
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self,
            RunState::Queued | RunState::Starting | RunState::Running | RunState::Cancelling
        )
    }

    pub fn label(&self) -> String {
        match self {
            RunState::Queued => "queued".into(),
            RunState::Starting => "starting".into(),
            RunState::Running => "running".into(),
            RunState::Cancelling => "cancelling".into(),
            RunState::Exited { status, .. } => status.clone(),
            RunState::Cancelled => "cancelled".into(),
            RunState::Failed(reason) => format!("failed: {reason}"),
        }
    }
}

/// A diagnostic from task output, with its path checked against the
/// workspace. `location` is `None` when the path is outside it (or could
/// not be resolved); the problem is still listed, but not navigable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskProblem {
    pub diagnostic: TaskDiagnostic,
    pub location: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskTest {
    pub result: TestResult,
    pub location: Option<PathBuf>,
}

/// Bounded byte ring keeping the newest output.
#[derive(Debug)]
struct ByteRing {
    capacity: usize,
    bytes: VecDeque<u8>,
    dropped: u64,
}

impl ByteRing {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            bytes: VecDeque::new(),
            dropped: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        let data = if data.len() > self.capacity {
            self.dropped += (data.len() - self.capacity) as u64;
            &data[data.len() - self.capacity..]
        } else {
            data
        };
        let overflow = (self.bytes.len() + data.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.bytes.drain(..overflow);
            self.dropped += overflow as u64;
        }
        self.bytes.extend(data);
    }

    fn text(&self) -> String {
        let (a, b) = self.bytes.as_slices();
        let mut all = Vec::with_capacity(self.bytes.len());
        all.extend_from_slice(a);
        all.extend_from_slice(b);
        let text = String::from_utf8_lossy(&all);
        if self.dropped > 0 {
            // Start at a line boundary after the cut, when there is one.
            let start = text.find('\n').map_or(0, |i| i + 1);
            format!(
                "[… {} earlier bytes were dropped …]\n{}",
                self.dropped,
                &text[start..]
            )
        } else {
            text.into_owned()
        }
    }

    fn tail(&self, bytes: usize) -> String {
        let skip = self.bytes.len().saturating_sub(bytes);
        let tail: Vec<u8> = self.bytes.iter().skip(skip).copied().collect();
        String::from_utf8_lossy(&tail).into_owned()
    }
}

#[derive(Debug)]
struct RunInner {
    state: RunState,
    stdout: ByteRing,
    stderr: ByteRing,
    problems: Vec<TaskProblem>,
    tests: Vec<TaskTest>,
    malformed: Vec<String>,
    /// Executables the tool reported building (newest last, bounded).
    artifacts: Vec<BuildArtifact>,
    /// Results not kept because of [`TaskLimits::max_items`].
    dropped_items: usize,
    handle: Option<ide_process::ProcessHandle>,
    program: Option<PathBuf>,
    cwd: Option<PathBuf>,
    started: Option<Instant>,
    finished: Option<Instant>,
}

/// Shared between the UI side and the run's threads.
struct RunShared {
    id: RunId,
    config: TaskConfig,
    provenance: Provenance,
    root: PathBuf,
    inner: Mutex<RunInner>,
    /// Set by cancel and by trust revocation; checked before spawning.
    cancel: AtomicBool,
    /// Trust was revoked (or the workspace closed): kill without grace.
    revoked: AtomicBool,
    parser: Mutex<Box<dyn OutputParser>>,
    limits: TaskLimits,
    waker: Arc<dyn Fn() + Send + Sync>,
}

impl fmt::Debug for RunShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunShared")
            .field("id", &self.id)
            .field("task", &self.config.id)
            .finish()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Who produced a run's command and results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provenance {
    Provider(ProviderId),
    Custom,
}

impl fmt::Display for Provenance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Provenance::Provider(id) => write!(f, "provider {id}"),
            Provenance::Custom => f.write_str("custom command"),
        }
    }
}

/// A run as the UI shows it.
#[derive(Debug, Clone)]
pub struct RunView {
    pub id: RunId,
    pub task: TaskId,
    pub label: String,
    pub action: TaskAction,
    pub state: RunState,
    pub provenance: Provenance,
    pub problems: Vec<TaskProblem>,
    pub tests: Vec<TaskTest>,
    /// Lines that looked like results but could not be read.
    pub malformed: Vec<String>,
    /// Executables the tool reported building, as the tool named them.
    pub artifacts: Vec<BuildArtifact>,
    pub dropped_items: usize,
    pub stdout_dropped: u64,
    pub stderr_dropped: u64,
    pub duration: Option<Duration>,
}

/// A read-only result for the AI host, with where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskResultSnapshot {
    pub run: RunId,
    pub task: String,
    pub action: TaskAction,
    pub provenance: String,
    pub workspace: PathBuf,
    /// The folder the task ran in, once started.
    pub cwd: Option<PathBuf>,
    pub state: String,
    pub problems: Vec<TaskProblem>,
    pub failed_tests: Vec<TestResult>,
    pub passed_tests: usize,
    pub skipped_tests: usize,
    /// The last few KiB of each stream, redacted.
    pub stdout_tail: String,
    pub stderr_tail: String,
}

impl TaskResultSnapshot {
    /// Plain-text rendering for a model prompt.
    pub fn to_text(&self) -> String {
        let mut out = format!(
            "Task: {} ({})\nSource: {}\nResult: {}\n",
            self.task,
            self.action.label(),
            self.provenance,
            self.state
        );
        if !self.problems.is_empty() {
            out.push_str("Problems:\n");
            for p in &self.problems {
                let d = &p.diagnostic;
                out.push_str(&format!(
                    "- {:?} {}:{}{}: {}\n",
                    d.severity,
                    d.path.display(),
                    d.line,
                    d.column.map(|c| format!(":{c}")).unwrap_or_default(),
                    d.message
                ));
            }
        }
        if !self.failed_tests.is_empty() || self.passed_tests > 0 {
            out.push_str(&format!(
                "Tests: {} passed, {} failed, {} skipped\n",
                self.passed_tests,
                self.failed_tests.len(),
                self.skipped_tests
            ));
            for t in &self.failed_tests {
                out.push_str(&format!(
                    "- FAILED {}{}\n",
                    t.name,
                    t.message
                        .as_deref()
                        .map(|m| format!(": {m}"))
                        .unwrap_or_default()
                ));
            }
        }
        if !self.stderr_tail.is_empty() {
            out.push_str("stderr (end):\n");
            out.push_str(&self.stderr_tail);
            out.push('\n');
        }
        if !self.stdout_tail.is_empty() {
            out.push_str("stdout (end):\n");
            out.push_str(&self.stdout_tail);
            out.push('\n');
        }
        out
    }
}

const SNAPSHOT_TAIL_BYTES: usize = 4 * 1024;
const SNAPSHOT_ITEMS: usize = 50;

/// Task configurations, runs and the queue of the open workspace.
pub(crate) struct TaskState {
    configs: Vec<TaskConfig>,
    runs: VecDeque<Arc<RunShared>>,
    queue: VecDeque<RunId>,
    supervisor: Supervisor,
    limits: TaskLimits,
    next_run: u64,
    next_custom: u64,
}

impl fmt::Debug for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskState")
            .field("configs", &self.configs.len())
            .field("runs", &self.runs.len())
            .finish()
    }
}

impl TaskState {
    pub(crate) fn new(limits: TaskLimits) -> Self {
        Self {
            configs: Vec::new(),
            runs: VecDeque::new(),
            queue: VecDeque::new(),
            supervisor: Supervisor::new(),
            limits,
            next_run: 1,
            next_custom: 1,
        }
    }

    fn run(&self, id: RunId) -> Option<&Arc<RunShared>> {
        self.runs.iter().find(|r| r.id == id)
    }

    fn running(&self) -> usize {
        self.runs
            .iter()
            .filter(|r| {
                matches!(
                    lock(&r.inner).state,
                    RunState::Starting | RunState::Running | RunState::Cancelling
                )
            })
            .count()
    }

    /// Drop the oldest finished runs beyond the history bound.
    fn trim_history(&mut self) {
        let mut finished = self
            .runs
            .iter()
            .filter(|r| !lock(&r.inner).state.is_active())
            .count();
        while finished > self.limits.history {
            let Some(pos) = self
                .runs
                .iter()
                .position(|r| !lock(&r.inner).state.is_active())
            else {
                break;
            };
            self.runs.remove(pos);
            finished -= 1;
        }
    }

    pub(crate) fn shutdown(&self, timeout: Duration) {
        for run in &self.runs {
            run.revoked.store(true, Ordering::SeqCst);
            run.cancel.store(true, Ordering::SeqCst);
        }
        self.supervisor.shutdown(timeout);
    }
}

impl Ide {
    // ---- configuration ----------------------------------------------------

    /// Tasks of the open workspace: provider tasks (after project
    /// discovery) followed by custom ones.
    pub fn task_configs(&self) -> &[TaskConfig] {
        &self.tasks.configs
    }

    pub fn task_config(&self, id: &TaskId) -> Option<&TaskConfig> {
        self.tasks.configs.iter().find(|c| &c.id == id)
    }

    /// Add a custom command; returns its id.
    pub fn add_custom_task(&mut self, mut config: TaskConfig) -> Result<TaskId, String> {
        if !config.is_custom() {
            return Err("only custom commands can be added".into());
        }
        check_config(&config, &self.tasks.limits)?;
        config.id = TaskId(format!("custom:{}", self.tasks.next_custom));
        self.tasks.next_custom += 1;
        let id = config.id.clone();
        self.tasks.configs.push(config);
        Ok(id)
    }

    /// Change a task's label, arguments, working directory or environment.
    /// A provider task keeps its provider command.
    pub fn update_task(&mut self, config: TaskConfig) -> Result<(), String> {
        check_config(&config, &self.tasks.limits)?;
        let existing = self
            .tasks
            .configs
            .iter_mut()
            .find(|c| c.id == config.id)
            .ok_or("the task no longer exists")?;
        if existing.is_custom() != config.is_custom()
            || (!config.is_custom() && existing.command != config.command)
        {
            return Err("a provider task's command cannot be replaced".into());
        }
        *existing = config;
        Ok(())
    }

    pub fn remove_custom_task(&mut self, id: &TaskId) -> Result<(), String> {
        let pos = self
            .tasks
            .configs
            .iter()
            .position(|c| &c.id == id && c.is_custom())
            .ok_or("only custom commands can be removed")?;
        self.tasks.configs.remove(pos);
        Ok(())
    }

    /// Bring provider tasks in line with the latest discovery, keeping the
    /// user's adjustments to tasks that still exist.
    pub(crate) fn sync_provider_tasks(&mut self) {
        let discovered: Vec<TaskConfig> = match &self.projects {
            ProjectsState::Ready(report) => report
                .tasks
                .iter()
                .map(TaskConfig::from_descriptor)
                .collect(),
            _ => return,
        };
        let old = std::mem::take(&mut self.tasks.configs);
        let mut configs: Vec<TaskConfig> = discovered
            .into_iter()
            .map(|fresh| {
                old.iter()
                    .find(|c| c.id == fresh.id)
                    .map(|c| TaskConfig {
                        label: fresh.label.clone(),
                        action: fresh.action,
                        target: fresh.target.clone(),
                        command: fresh.command.clone(),
                        ..c.clone()
                    })
                    .unwrap_or(fresh)
            })
            .collect();
        configs.extend(old.into_iter().filter(TaskConfig::is_custom));
        self.tasks.configs = configs;
    }

    // ---- running ----------------------------------------------------------

    /// Queue `task`. Needs workspace execution trust now and again when the
    /// process starts.
    pub fn run_task(&mut self, task: &TaskId) -> Result<RunId, String> {
        let authorization = self.authorize(Permission::WorkspaceExecution)?;
        let config = self
            .task_config(task)
            .cloned()
            .ok_or_else(|| format!("unknown task `{task}`"))?;
        if self.tasks.queue.len() >= self.tasks.limits.max_queued {
            return Err(format!(
                "{} tasks are already waiting; cancel one or wait",
                self.tasks.queue.len()
            ));
        }
        // A provider task needs its toolchain; say what is missing instead
        // of letting the tool fail with its own message.
        if let Some(project) = &config.project {
            let path_var = config
                .env
                .iter()
                .find(|v| v.name == "PATH")
                .map(|v| OsString::from(&v.value));
            if let Some(Ok(ToolchainStatus::Missing { guidance, .. })) =
                self.toolchain_status_with(project, path_var)
            {
                return Err(guidance);
            }
        }
        // Refuse early where the scope is known (the project, or the
        // configured working folder); the launch checks the final one.
        let scope = match (&config.project, &config.cwd) {
            (_, Some(rel)) => relative_inside(rel).map(|rel| authorization.root.join(rel)),
            (Some(project), None) => match &self.projects {
                ProjectsState::Ready(report) => report
                    .projects
                    .iter()
                    .find(|p| &p.id == project)
                    .map(|p| p.root.clone()),
                _ => None,
            },
            (None, None) => Some(authorization.root.clone()),
        };
        if let Some(scope) = scope {
            self.authorize_scope(Permission::WorkspaceExecution, &scope)?;
        }
        let provenance = match &config.command {
            TaskCommand::Provider { provider, .. } => Provenance::Provider(provider.clone()),
            TaskCommand::Custom { .. } => Provenance::Custom,
        };
        let id = RunId(self.tasks.next_run);
        self.tasks.next_run += 1;
        let limits = self.tasks.limits.clone();
        let run = Arc::new(RunShared {
            id,
            config,
            provenance,
            root: authorization.root.clone(),
            inner: Mutex::new(RunInner {
                state: RunState::Queued,
                stdout: ByteRing::new(limits.output_bytes),
                stderr: ByteRing::new(limits.output_bytes),
                problems: Vec::new(),
                tests: Vec::new(),
                malformed: Vec::new(),
                artifacts: Vec::new(),
                dropped_items: 0,
                handle: None,
                program: None,
                cwd: None,
                started: None,
                finished: None,
            }),
            cancel: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
            parser: Mutex::new(Box::new(RawOutput)),
            limits,
            waker: Arc::clone(&self.waker),
        });
        self.tasks.runs.push_back(run);
        self.tasks.queue.push_back(id);
        self.start_queued_tasks();
        Ok(id)
    }

    /// Run the first task of `action` (for "Build" and "Test" shortcuts).
    pub fn run_task_action(&mut self, action: TaskAction) -> Result<RunId, String> {
        self.run_task_action_for(action, None)
    }

    /// Like [`Ide::run_task_action`], but in a workspace with several
    /// projects the task of the innermost discovered project containing
    /// `file` (the active file) wins over the first configured one.
    pub fn run_task_action_for(
        &mut self,
        action: TaskAction,
        file: Option<&std::path::Path>,
    ) -> Result<RunId, String> {
        let owner = file.and_then(|file| match &self.projects {
            crate::ProjectsState::Ready(report) => report
                .projects
                .iter()
                .filter(|p| file.starts_with(&p.root))
                .max_by_key(|p| p.root.components().count())
                .map(|p| p.id.clone()),
            _ => None,
        });
        let candidates = || self.tasks.configs.iter().filter(|c| c.action == action);
        let id = owner
            .and_then(|owner| candidates().find(|c| c.project.as_deref() == Some(owner.as_str())))
            .or_else(|| candidates().next())
            .map(|c| c.id.clone())
            .ok_or_else(|| format!("no {} task is configured", action.label().to_lowercase()))?;
        self.run_task(&id)
    }

    /// Cancel a run: a queued run is dropped, a running one is asked to stop
    /// and its whole process tree is killed after the grace period.
    pub fn cancel_task(&mut self, run: RunId) {
        self.tasks.queue.retain(|r| *r != run);
        let Some(shared) = self.tasks.run(run).cloned() else {
            return;
        };
        shared.cancel.store(true, Ordering::SeqCst);
        let mut inner = lock(&shared.inner);
        match inner.state {
            RunState::Queued => {
                inner.state = RunState::Cancelled;
                inner.finished = Some(Instant::now());
            }
            RunState::Starting | RunState::Running => {
                inner.state = RunState::Cancelling;
                if let Some(handle) = &inner.handle {
                    handle.terminate(shared.limits.cancel_grace);
                }
            }
            _ => {}
        }
    }

    /// Trust was revoked or the workspace changed: drop the queue and kill
    /// every running task immediately.
    pub(crate) fn cancel_all_tasks(&mut self, reason: &str) {
        self.tasks.queue.clear();
        for run in &self.tasks.runs {
            run.revoked.store(true, Ordering::SeqCst);
            run.cancel.store(true, Ordering::SeqCst);
            let mut inner = lock(&run.inner);
            match inner.state {
                RunState::Queued => {
                    inner.state = RunState::Failed(reason.into());
                    inner.finished = Some(Instant::now());
                }
                RunState::Starting | RunState::Running | RunState::Cancelling => {
                    inner.state = RunState::Cancelling;
                    if let Some(handle) = &inner.handle {
                        handle.kill();
                    }
                }
                _ => {}
            }
        }
    }

    /// Forget runs and configurations (another folder was opened).
    pub(crate) fn reset_tasks(&mut self) {
        self.cancel_all_tasks("the folder was closed");
        self.tasks.configs.clear();
        self.tasks.runs.retain(|r| lock(&r.inner).state.is_active());
    }

    /// Start queued runs while there is capacity. Called from `poll`.
    pub(crate) fn start_queued_tasks(&mut self) {
        while self.tasks.running() < self.tasks.limits.max_running {
            let Some(id) = self.tasks.queue.pop_front() else {
                break;
            };
            let Some(run) = self.tasks.run(id).cloned() else {
                continue;
            };
            // Re-check trust at start, not only when queued.
            let authorized = self
                .authorize(Permission::WorkspaceExecution)
                .ok()
                .filter(|a| a.root == run.root);
            if authorized.is_none() {
                let mut inner = lock(&run.inner);
                inner.state =
                    RunState::Failed("this folder is restricted; trust it to run its tools".into());
                inner.finished = Some(Instant::now());
                continue;
            }
            let provider = match &run.config.command {
                TaskCommand::Provider {
                    provider, project, ..
                } => {
                    let found = self.providers.get(provider).cloned();
                    let project = match &self.projects {
                        ProjectsState::Ready(report) => {
                            report.projects.iter().find(|p| &p.id == project).cloned()
                        }
                        _ => None,
                    };
                    match (found, project) {
                        (Some(p), Some(project)) => Some((p, project)),
                        _ => {
                            let mut inner = lock(&run.inner);
                            inner.state = RunState::Failed(
                                "the task's provider or project is no longer available".into(),
                            );
                            inner.finished = Some(Instant::now());
                            continue;
                        }
                    }
                }
                TaskCommand::Custom { .. } => None,
            };
            lock(&run.inner).state = RunState::Starting;
            let supervisor = self.tasks.supervisor.clone();
            let path_var = std::env::var_os("PATH");
            let Some(scope) = self.scope_check(Permission::WorkspaceExecution) else {
                continue;
            };
            let spawned = std::thread::Builder::new()
                .name("task-launch".into())
                .spawn(move || launch(&run, provider, &supervisor, path_var, &scope));
            if let Err(err) = spawned {
                log::error!("could not start task thread: {err}");
            }
        }
        self.tasks.trim_history();
    }

    // ---- results ----------------------------------------------------------

    /// Runs, oldest first.
    pub fn task_runs(&self) -> Vec<RunView> {
        self.tasks.runs.iter().map(|r| view(r)).collect()
    }

    pub fn task_run(&self, run: RunId) -> Option<RunView> {
        self.tasks.run(run).map(|r| view(r))
    }

    /// The toolchain a discovered project would use: found (with the
    /// version it selects, such as the .NET SDK `global.json` picks) or
    /// missing (with setup guidance). Reads files only; runs nothing.
    pub fn toolchain_status(&self, project: &str) -> Option<Result<ToolchainStatus, String>> {
        self.toolchain_status_with(project, None)
    }

    fn toolchain_status_with(
        &self,
        project: &str,
        path_var: Option<OsString>,
    ) -> Option<Result<ToolchainStatus, String>> {
        let ProjectsState::Ready(report) = &self.projects else {
            return None;
        };
        let descriptor = report.projects.iter().find(|p| p.id == project)?;
        let provider = self
            .languages
            .get(&descriptor.language)
            .and_then(|l| l.providers.get(ProviderRole::Toolchain))
            .and_then(|id| self.providers.get(id))?;
        let request = ToolchainRequest {
            project: Some(descriptor.clone()),
            path_var: path_var.or_else(|| std::env::var_os("PATH")),
        };
        Some(
            provider
                .discover_toolchain(&request, &CancelToken::new())
                .map_err(|e| e.to_string()),
        )
    }

    /// A debugger launch plan for an executable that `run` reported
    /// building. The program path is the tool's own artifact path, never a
    /// guess; the provider checks it exists and finds the user's adapter.
    /// Needs workspace execution trust.
    pub fn debug_launch_plan(
        &self,
        run: RunId,
        target: &str,
        args: Vec<String>,
    ) -> Result<LaunchPlan, String> {
        self.authorize(Permission::WorkspaceExecution)?;
        let shared = self.tasks.run(run).ok_or("that task run is gone")?;
        let artifact = {
            let inner = lock(&shared.inner);
            inner
                .artifacts
                .iter()
                .rev()
                .find(|a| a.target == target && !a.test)
                .or_else(|| inner.artifacts.iter().rev().find(|a| a.target == target))
                .cloned()
        }
        .ok_or_else(|| {
            format!(
                "`{}` did not build an executable named `{target}`",
                shared.config.label
            )
        })?;
        let project = shared
            .config
            .project
            .as_deref()
            .and_then(|id| match &self.projects {
                ProjectsState::Ready(report) => report.projects.iter().find(|p| p.id == id),
                _ => None,
            })
            .ok_or("the task has no discovered project to debug")?;
        let provider = self
            .languages
            .get(&project.language)
            .and_then(|l| l.providers.get(ProviderRole::Debug))
            .and_then(|id| self.providers.get(id))
            .ok_or_else(|| format!("no debug provider for {}", project.language))?;
        let config = DebugConfig {
            toolchain: project.toolchain.clone(),
            name: artifact.target.clone(),
            project: Some(project.id.clone()),
            request: DebugRequest::Launch {
                program: artifact.executable.clone(),
                args,
            },
        };
        provider.debug_plan(&config).map_err(|e| e.to_string())
    }

    /// A debugger launch plan for a source program in the workspace (for
    /// languages that run sources directly, such as a Python script), with
    /// the project's selected toolchain. Needs workspace execution trust.
    pub fn debug_launch_plan_for_program(
        &self,
        project: &str,
        program: &Path,
        args: Vec<String>,
    ) -> Result<LaunchPlan, String> {
        let authorization = self.authorize(Permission::WorkspaceExecution)?;
        let program = inside(&authorization.root, &authorization.root, program)
            .filter(|p| p.is_file())
            .ok_or("the program must be a file inside the open folder")?;
        let ProjectsState::Ready(report) = &self.projects else {
            return Err("projects have not been discovered yet".into());
        };
        let project = report
            .projects
            .iter()
            .find(|p| p.id == project)
            .ok_or_else(|| format!("unknown project `{project}`"))?;
        let provider = self
            .languages
            .get(&project.language)
            .and_then(|l| l.providers.get(ProviderRole::Debug))
            .and_then(|id| self.providers.get(id))
            .ok_or_else(|| format!("no debug provider for {}", project.language))?;
        let config = DebugConfig {
            toolchain: project.toolchain.clone(),
            name: program
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            project: Some(project.id.clone()),
            request: DebugRequest::Launch { program, args },
        };
        provider.debug_plan(&config).map_err(|e| e.to_string())
    }

    /// The kept output of one stream, with a marker for dropped bytes.
    pub fn task_output(&self, run: RunId, stream: OutputStream) -> Option<String> {
        let shared = self.tasks.run(run)?;
        let inner = lock(&shared.inner);
        Some(match stream {
            OutputStream::Stdout => inner.stdout.text(),
            OutputStream::Stderr => inner.stderr.text(),
        })
    }

    /// Go to a problem reported by a run (only if it is in the workspace).
    pub fn open_task_problem(&mut self, run: RunId, index: usize) -> Vec<IdeEvent> {
        let target = self.tasks.run(run).and_then(|r| {
            let inner = lock(&r.inner);
            let p = inner.problems.get(index)?;
            Some((p.location.clone(), p.diagnostic.line, p.diagnostic.column))
        });
        self.open_task_location(target)
    }

    /// Go to where a test failed (only if it is in the workspace).
    pub fn open_task_test(&mut self, run: RunId, index: usize) -> Vec<IdeEvent> {
        let target = self.tasks.run(run).and_then(|r| {
            let inner = lock(&r.inner);
            let t = inner.tests.get(index)?;
            let line = t.result.location.as_ref().map(|(_, l)| *l)?;
            Some((t.location.clone(), line, None))
        });
        self.open_task_location(target)
    }

    fn open_task_location(
        &mut self,
        target: Option<(Option<PathBuf>, u32, Option<u32>)>,
    ) -> Vec<IdeEvent> {
        let mut events = Vec::new();
        match target {
            Some((Some(path), line, column)) => {
                let position = Utf16Position {
                    line: line.saturating_sub(1),
                    character: column.unwrap_or(1).saturating_sub(1),
                };
                self.go_to_path(&path, position, &mut events);
            }
            Some((None, ..)) => events.push(IdeEvent::Notice(Notice::Info(
                "That location is outside the open folder".into(),
            ))),
            None => {}
        }
        events
    }

    /// A read-only, redacted result for the AI host. Environment values and
    /// arguments are never included.
    pub fn task_result_snapshot(&self, run: RunId) -> Option<TaskResultSnapshot> {
        let shared = self.tasks.run(run)?;
        let inner = lock(&shared.inner);
        let redact = |text: String| {
            text.lines()
                .map(ide_process::redact)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let count = |o: TestOutcome| inner.tests.iter().filter(|t| t.result.outcome == o).count();
        Some(TaskResultSnapshot {
            run,
            task: shared.config.label.clone(),
            action: shared.config.action,
            provenance: shared.provenance.to_string(),
            workspace: shared.root.clone(),
            cwd: inner.cwd.clone(),
            state: inner.state.label(),
            problems: inner
                .problems
                .iter()
                .take(SNAPSHOT_ITEMS)
                .cloned()
                .collect(),
            failed_tests: inner
                .tests
                .iter()
                .filter(|t| t.result.outcome == TestOutcome::Failed)
                .take(SNAPSHOT_ITEMS)
                .map(|t| t.result.clone())
                .collect(),
            passed_tests: count(TestOutcome::Passed),
            skipped_tests: count(TestOutcome::Skipped),
            stdout_tail: redact(inner.stdout.tail(SNAPSHOT_TAIL_BYTES)),
            stderr_tail: redact(inner.stderr.tail(SNAPSHOT_TAIL_BYTES)),
        })
    }

    /// Start queued runs that now have room. Called from `poll`; finished
    /// runs wake the UI, so no polling is needed.
    pub(crate) fn tasks_tick(&mut self) {
        if !self.tasks.queue.is_empty() {
            self.start_queued_tasks();
        }
    }

    pub(crate) fn shutdown_tasks(&mut self, timeout: Duration) {
        self.tasks.queue.clear();
        self.tasks.shutdown(timeout);
    }
}

fn view(run: &RunShared) -> RunView {
    let inner = lock(&run.inner);
    RunView {
        id: run.id,
        task: run.config.id.clone(),
        label: run.config.label.clone(),
        action: run.config.action,
        state: inner.state.clone(),
        provenance: run.provenance.clone(),
        problems: inner.problems.clone(),
        tests: inner.tests.clone(),
        malformed: inner.malformed.clone(),
        artifacts: inner.artifacts.clone(),
        dropped_items: inner.dropped_items,
        stdout_dropped: inner.stdout.dropped,
        stderr_dropped: inner.stderr.dropped,
        duration: inner.started.map(|s| {
            inner
                .finished
                .unwrap_or_else(Instant::now)
                .saturating_duration_since(s)
        }),
    }
}

// ---- validation --------------------------------------------------------------

const MAX_ARGS_BYTES: usize = 256 * 1024;
const MAX_ENV_VALUE: usize = 32 * 1024;

fn check_config(config: &TaskConfig, limits: &TaskLimits) -> Result<(), String> {
    if config.label.trim().is_empty() {
        return Err("the task needs a name".into());
    }
    if let TaskCommand::Custom { program, args } = &config.command {
        if program.trim().is_empty() {
            return Err("the command needs a program".into());
        }
        check_args(std::iter::once(program).chain(args))?;
    }
    check_args(config.extra_args.iter())?;
    if let Some(cwd) = &config.cwd {
        relative_inside(cwd)
            .ok_or("the working directory must be a folder inside the workspace")?;
    }
    if config.env.len() > limits.max_env {
        return Err(format!("at most {} environment variables", limits.max_env));
    }
    for var in &config.env {
        check_env_name(&var.name)?;
        if var.value.contains('\0') || var.value.len() > MAX_ENV_VALUE {
            return Err(format!("the value of {} is not allowed", var.name));
        }
    }
    Ok(())
}

fn check_args<'a>(args: impl Iterator<Item = &'a String>) -> Result<(), String> {
    let mut total = 0;
    for arg in args {
        if arg.contains('\0') {
            return Err("arguments cannot contain NUL characters".into());
        }
        total += arg.len();
    }
    if total > MAX_ARGS_BYTES {
        return Err("the arguments are too long".into());
    }
    Ok(())
}

fn check_env_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 256
        || name.contains('=')
        || name.contains('\0')
        || name.chars().any(char::is_whitespace)
    {
        return Err(format!("`{name}` is not a valid environment variable name"));
    }
    Ok(())
}

/// A relative path with no `..`, root or prefix parts.
fn relative_inside(path: &Path) -> Option<&Path> {
    path.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        .then_some(path)
}

/// Resolve `path` (relative to `base`) and require it inside `root`.
/// Existing paths are canonicalised (following links); others are
/// normalised lexically below the canonical parent.
fn inside(root: &Path, base: &Path, path: &Path) -> Option<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let resolved = crate::workspace::canonicalize(&joined).ok().or_else(|| {
        let mut out = PathBuf::new();
        for c in joined.components() {
            match c {
                Component::ParentDir => {
                    out.pop();
                }
                Component::CurDir => {}
                other => out.push(other),
            }
        }
        Some(out)
    })?;
    resolved.starts_with(root).then_some(resolved)
}

/// Program, arguments, working directory, environment and output parser.
type Command = (
    String,
    Vec<String>,
    PathBuf,
    Vec<(String, String)>,
    Box<dyn OutputParser>,
);

/// The final command: resolve with the provider (if any), apply the user's
/// adjustments and check everything.
fn prepare(
    run: &RunShared,
    provider: Option<(Arc<dyn LanguageProvider>, ProjectDescriptor)>,
    path_var: Option<OsString>,
) -> Result<(ProcessSpec, Box<dyn OutputParser>), String> {
    let config = &run.config;
    let root = &run.root;
    let (program, mut args, mut cwd, mut env, parser): Command = match (&config.command, provider) {
        (TaskCommand::Custom { program, args }, _) => (
            program.clone(),
            args.clone(),
            root.clone(),
            Vec::new(),
            Box::new(RawOutput),
        ),
        (TaskCommand::Provider { task, .. }, Some((provider, project))) => {
            let descriptor = TaskDescriptor {
                id: task.clone(),
                label: config.label.clone(),
                provider: provider.id().clone(),
                project: project.id.clone(),
                target: config.target.clone(),
                action: config.action,
            };
            let plan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                provider.resolve_task(&project, &descriptor)
            }))
            .map_err(|_| "the task provider panicked".to_string())?
            .map_err(|e| e.to_string())?;
            let TaskPlan { invocation, parser } = plan;
            (
                invocation.program.to_string_lossy().into_owned(),
                invocation.args,
                invocation.cwd,
                invocation.env.into_iter().collect(),
                parser,
            )
        }
        (TaskCommand::Provider { .. }, None) => {
            return Err("the task's provider is not available".into());
        }
    };
    args.extend(config.extra_args.iter().cloned());
    if let Some(rel) = &config.cwd {
        cwd = root
            .join(relative_inside(rel).ok_or("the working directory is outside the workspace")?);
    }
    let cwd = inside(root, root, &cwd)
        .filter(|p| p.is_dir())
        .ok_or_else(|| {
            format!(
                "the working directory {} is not a folder in the workspace",
                cwd.display()
            )
        })?;
    for var in &config.env {
        check_env_name(&var.name)?;
        env.retain(|(name, _)| name != &var.name);
        env.push((var.name.clone(), var.value.clone()));
    }
    for (name, _) in &env {
        check_env_name(name)?;
    }
    check_args(args.iter())?;
    // The program: a path (inside the workspace when relative) or a name on
    // the absolute entries of PATH (the task's own PATH, if it sets one).
    let program_path = Path::new(&program);
    let resolved = if program_path.is_absolute() {
        program_path
            .is_file()
            .then(|| program_path.to_path_buf())
            .ok_or_else(|| format!("`{program}` does not exist"))?
    } else if program_path.components().count() > 1 {
        inside(root, &cwd, program_path)
            .filter(|p| p.is_file())
            .ok_or_else(|| format!("`{program}` is not a file inside the workspace"))?
    } else {
        let path = env
            .iter()
            .find(|(name, _)| name == "PATH")
            .map(|(_, v)| OsString::from(v))
            .or(path_var);
        find_on_path(&program, path.as_deref())
            .ok_or_else(|| format!("`{program}` was not found on PATH"))?
    };
    let owner = Owner {
        workspace: root.clone(),
        provider: format!("task:{}", config.id),
        operation: run.id.0,
    };
    let mut spec = ProcessSpec::new(&resolved, &cwd, owner).args(&args);
    spec.env = env
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    // Build tools need their toolchain variables (CARGO_HOME, DOTNET_ROOT,
    // …); secrets are still filtered out.
    spec.env_policy = ide_process::EnvPolicy::InheritWithoutSecrets;
    spec.stdin = Input::Null;
    spec.stdout = OutputMode::Piped;
    spec.stderr = ErrorMode::Piped;
    Ok((spec, parser))
}

fn finish(run: &RunShared, state: RunState) {
    {
        let mut inner = lock(&run.inner);
        inner.state = state;
        inner.finished = Some(Instant::now());
        inner.handle = None;
    }
    (run.waker)();
}

/// Runs on its own thread: prepare, start, read output, wait.
fn launch(
    run: &Arc<RunShared>,
    provider: Option<(Arc<dyn LanguageProvider>, ProjectDescriptor)>,
    supervisor: &Supervisor,
    path_var: Option<OsString>,
    scope: &crate::trust::ScopeCheck,
) {
    let (spec, parser) = match prepare(run, provider, path_var) {
        Ok(prepared) => prepared,
        Err(reason) => return finish(run, RunState::Failed(reason)),
    };
    // The actual working folder and a program inside the workspace: the
    // nearest trust decision must allow them and nothing below the
    // working folder may be restricted.
    let program_inside = spec.program.starts_with(&run.root);
    if let Err(reason) = scope.allows_scope(&spec.cwd).and_then(|()| {
        if program_inside {
            scope.allows_path(&spec.program)
        } else {
            Ok(())
        }
    }) {
        return finish(run, RunState::Failed(reason));
    }
    *lock(&run.parser) = parser;
    // Last check before the process exists.
    if run.revoked.load(Ordering::SeqCst) {
        return finish(run, RunState::Failed("trust was revoked".into()));
    }
    if run.cancel.load(Ordering::SeqCst) {
        return finish(run, RunState::Cancelled);
    }
    let program = spec.program.clone();
    let cwd = spec.cwd.clone();
    let mut handle = match supervisor.spawn(spec, None) {
        Ok(handle) => handle,
        Err(err) => return finish(run, RunState::Failed(err.to_string())),
    };
    log::info!("task {} started: {}", run.config.id, program.display());
    let readers: Vec<_> = [
        handle
            .take_stdout()
            .map(|s| (OutputStream::Stdout, Box::new(s) as Box<dyn Read + Send>)),
        handle
            .take_stderr()
            .map(|s| (OutputStream::Stderr, Box::new(s) as Box<dyn Read + Send>)),
    ]
    .into_iter()
    .flatten()
    .collect();
    let watcher = handle.watcher();
    {
        let mut inner = lock(&run.inner);
        inner.program = Some(program);
        inner.cwd = Some(cwd);
        inner.started = Some(Instant::now());
        if inner.state == RunState::Starting {
            inner.state = RunState::Running;
        }
        // Cancelled or revoked while starting: stop it now.
        if run.revoked.load(Ordering::SeqCst) {
            handle.kill();
        } else if run.cancel.load(Ordering::SeqCst) {
            inner.state = RunState::Cancelling;
            handle.terminate(run.limits.cancel_grace);
        }
        inner.handle = Some(handle);
    }
    (run.waker)();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let count = readers.len();
    for (stream, reader) in readers {
        let run = Arc::clone(run);
        let done = done_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("task-output".into())
            .spawn(move || {
                read_stream(&run, stream, reader);
                let _ = done.send(());
            });
        if let Err(err) = spawned {
            log::error!("could not start task output thread: {err}");
            let _ = done_tx.send(());
        }
    }
    drop(done_tx);
    let report = loop {
        if let Some(report) = watcher.wait_timeout(Duration::from_secs(3600)) {
            break report;
        }
    };
    // A descendant that escaped could hold a pipe open; do not wait forever.
    let deadline = Instant::now() + Duration::from_millis(500);
    for _ in 0..count {
        let left = deadline.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            break;
        }
    }
    {
        let mut items = Vec::new();
        lock(&run.parser).finish(&mut items);
        let mut inner = lock(&run.inner);
        let cwd = inner.cwd.clone().unwrap_or_else(|| run.root.clone());
        for item in items {
            keep_item(&mut inner, item, &run.root, &cwd, run.limits.max_items);
        }
    }
    let state = if run.revoked.load(Ordering::SeqCst) {
        RunState::Failed("stopped because trust was revoked".into())
    } else if report.reason == ExitReason::Killed || run.cancel.load(Ordering::SeqCst) {
        RunState::Cancelled
    } else {
        RunState::Exited {
            code: report.code,
            success: report.success,
            status: report.status.clone(),
        }
    };
    log::info!("task {} ended: {}", run.config.id, state.label());
    finish(run, state);
}

/// Read one stream into its ring, feeding complete lines to the parser.
fn read_stream(run: &RunShared, stream: OutputStream, mut reader: Box<dyn Read + Send>) {
    let mut buf = vec![0u8; 8192];
    let mut line: Vec<u8> = Vec::new();
    let max = run.limits.max_line_bytes;
    let mut last_wake = Instant::now();
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let chunk = &buf[..n];
        {
            let mut inner = lock(&run.inner);
            match stream {
                OutputStream::Stdout => inner.stdout.push(chunk),
                OutputStream::Stderr => inner.stderr.push(chunk),
            }
        }
        for &b in chunk {
            if b == b'\n' {
                parse_line(run, stream, &line);
                line.clear();
            } else if line.len() < max {
                line.push(b);
            }
        }
        // Coalesce repaints while output floods in.
        if last_wake.elapsed() >= Duration::from_millis(50) {
            last_wake = Instant::now();
            (run.waker)();
        }
    }
    if !line.is_empty() {
        parse_line(run, stream, &line);
    }
    (run.waker)();
}

fn parse_line(run: &RunShared, stream: OutputStream, line: &[u8]) {
    let text = String::from_utf8_lossy(line);
    let text = text.strip_suffix('\r').unwrap_or(&text);
    let mut items = Vec::new();
    // Provider code: a panic loses this line's results, not the run.
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        lock(&run.parser).line(stream, text, &mut items);
    }));
    if parsed.is_err() {
        items.push(ParsedItem::Malformed(
            "the output parser failed on a line".into(),
        ));
    }
    if items.is_empty() {
        return;
    }
    let mut inner = lock(&run.inner);
    let cwd = inner.cwd.clone().unwrap_or_else(|| run.root.clone());
    for item in items {
        keep_item(&mut inner, item, &run.root, &cwd, run.limits.max_items);
    }
}

fn keep_item(inner: &mut RunInner, item: ParsedItem, root: &Path, cwd: &Path, max: usize) {
    if let ParsedItem::Artifact(artifact) = item {
        // Only what the tool says it wrote, as an absolute path; a rebuild
        // replaces the earlier entry for the same file.
        if artifact.executable.is_absolute() {
            inner
                .artifacts
                .retain(|a| a.executable != artifact.executable);
            if inner.artifacts.len() >= MAX_ARTIFACTS {
                inner.artifacts.remove(0);
            }
            inner.artifacts.push(artifact);
        }
        return;
    }
    let kept = inner.problems.len() + inner.tests.len() + inner.malformed.len();
    if kept >= max {
        inner.dropped_items += 1;
        return;
    }
    match item {
        ParsedItem::Diagnostic(diagnostic) => {
            let location = (diagnostic.line > 0)
                .then(|| inside(root, cwd, &diagnostic.path))
                .flatten();
            inner.problems.push(TaskProblem {
                diagnostic,
                location,
            });
            // Errors first, stable otherwise.
            inner
                .problems
                .sort_by_key(|p| p.diagnostic.severity != TaskSeverity::Error);
        }
        ParsedItem::Test(result) => {
            let location = result
                .location
                .as_ref()
                .filter(|(_, line)| *line > 0)
                .and_then(|(path, _)| inside(root, cwd, path));
            inner.tests.push(TaskTest { result, location });
        }
        ParsedItem::Artifact(_) => {}
        ParsedItem::Malformed(text) => {
            let mut text = text;
            if text.len() > 512 {
                let mut end = 512;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                text.push('…');
            }
            inner.malformed.push(text);
        }
    }
}
