//! Supervision of external processes the IDE starts on the user's behalf
//! (language servers now; build tools, tasks and debug adapters later).
//!
//! Guarantees on supported platforms:
//! - **Typed launch.** Executable, argument vector, working directory and
//!   environment are explicit. Nothing goes through a shell.
//! - **Minimal environment.** By default only an allowlist of variables a
//!   toolchain needs is passed on; anything whose name looks like a secret
//!   is dropped.
//! - **Owned process tree.** On Unix the child leads a new process group;
//!   on Windows it is placed in a job object that kills every member when
//!   closed. Stopping terminates the whole tree, never an unrelated process.
//! - **No blocking in callers.** A monitor thread owns the wait and the
//!   reap; `kill` and `terminate` only signal. Output pipes are always
//!   drained and kept within fixed bounds.
//!
//! The supervisor does not decide *whether* something may run: callers
//! check workspace trust before calling [`Supervisor::spawn`].

pub mod framing;
mod output;
mod platform;
pub mod session;

use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

pub use output::redact;

/// Who a process belongs to, for status, logs and clean-up.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Owner {
    /// Canonical workspace root.
    pub workspace: PathBuf,
    /// Provider, e.g. a language server id.
    pub provider: String,
    /// Operation or generation within the provider.
    pub operation: u64,
}

/// Which inherited environment variables reach the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvPolicy {
    /// Allowlisted toolchain, locale and system variables only.
    Minimal,
    /// Everything except variables that look like secrets.
    InheritWithoutSecrets,
}

/// Standard input of the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Null,
    Piped,
}

/// Standard output of the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    Null,
    /// Handed to the caller (e.g. a protocol transport).
    Piped,
    /// Collected up to `limit` bytes; the rest is drained and dropped.
    Capture {
        limit: usize,
    },
}

/// Standard error of the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorMode {
    /// Kept as a bounded, redacted tail of lines ([`ProcessHandle::stderr_tail`]).
    Tail,
    /// Handed to the caller, who must drain it (e.g. a task output reader).
    Piped,
}

/// Everything needed to launch one process.
#[derive(Debug, Clone)]
pub struct ProcessSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// Variables set explicitly, after the policy is applied.
    pub env: Vec<(OsString, OsString)>,
    pub env_policy: EnvPolicy,
    pub stdin: Input,
    pub stdout: OutputMode,
    pub stderr: ErrorMode,
    /// Lines of stderr kept for diagnostics ([`ErrorMode::Tail`]).
    pub stderr_lines: usize,
    /// Longer lines are truncated (applies to stderr).
    pub max_line_bytes: usize,
    /// Kill the tree if it is still running after this long.
    pub deadline: Option<Duration>,
    pub owner: Owner,
}

impl ProcessSpec {
    pub fn new(program: impl Into<PathBuf>, cwd: impl Into<PathBuf>, owner: Owner) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            env: Vec::new(),
            env_policy: EnvPolicy::Minimal,
            stdin: Input::Null,
            stdout: OutputMode::Null,
            stderr: ErrorMode::Tail,
            stderr_lines: 40,
            max_line_bytes: 4096,
            deadline: None,
            owner,
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_owned()));
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    #[error("`{program}` was not found")]
    NotFound { program: String },
    #[error("failed to start `{program}`: {source}")]
    Spawn {
        program: String,
        source: std::io::Error,
    },
    /// The process could not be placed under ownership; it was killed.
    #[error("could not take ownership of `{program}`'s process tree: {message}")]
    Containment { program: String, message: String },
    #[error("the supervisor is shutting down")]
    ShuttingDown,
}

/// Why a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// Exited on its own.
    Exited,
    /// Killed at the caller's request.
    Killed,
    /// Killed because [`ProcessSpec::deadline`] passed.
    DeadlineExceeded,
}

#[derive(Debug, Clone)]
pub struct ExitReport {
    pub reason: ExitReason,
    /// Exit code, if the process exited normally.
    pub code: Option<i32>,
    pub success: bool,
    /// Human-readable status, e.g. "exit code 1" or "signal 9".
    pub status: String,
    /// Captured stdout ([`OutputMode::Capture`]).
    pub stdout: Vec<u8>,
    pub stdout_truncated: bool,
    /// Redacted stderr tail.
    pub stderr_tail: Vec<String>,
}

type Waker = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug)]
struct State {
    /// The root was reaped; its id may now be reused, so no more signals.
    reaped: bool,
    /// Reason recorded by the first kill request.
    kill_reason: Option<ExitReason>,
    /// Force kill at this instant (after a graceful terminate or deadline).
    kill_at: Option<Instant>,
    report: Option<ExitReport>,
}

struct Shared {
    pid: u32,
    owner: Owner,
    state: Mutex<State>,
    changed: Condvar,
    tree: platform::Tree,
    stderr: Arc<Mutex<VecDeque<String>>>,
    waker: Option<Waker>,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("pid", &self.pid)
            .field("owner", &self.owner)
            .finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    /// Kill the tree now, unless it was already reaped.
    fn kill(&self, reason: ExitReason) {
        let mut state = lock(&self.state);
        state.kill_reason.get_or_insert(reason);
        if !state.reaped {
            self.tree.kill();
        }
        self.changed.notify_all();
    }

    /// Ask the tree to stop, killing it after `grace`.
    fn terminate(&self, grace: Duration) {
        let mut state = lock(&self.state);
        if state.reaped {
            return;
        }
        state.kill_reason.get_or_insert(ExitReason::Killed);
        self.tree.terminate();
        let at = Instant::now() + grace;
        state.kill_at = Some(state.kill_at.map_or(at, |t| t.min(at)));
        self.changed.notify_all();
    }
}

#[derive(Debug, Default)]
struct Registry {
    live: HashMap<u64, Arc<Shared>>,
    closed: bool,
}

/// Starts processes and keeps track of every live one, so the application
/// can shut down without leaving orphans.
#[derive(Debug, Clone, Default)]
pub struct Supervisor {
    registry: Arc<Mutex<Registry>>,
    next_id: Arc<AtomicU64>,
}

impl Supervisor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a process. Never blocks on the child. `waker` (if any) is
    /// called from a background thread when the process ends.
    pub fn spawn(
        &self,
        spec: ProcessSpec,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<ProcessHandle, SpawnError> {
        if lock(&self.registry).closed {
            return Err(SpawnError::ShuttingDown);
        }
        let program = spec.program.display().to_string();
        #[cfg(windows)]
        let resolved = {
            let path_var = spec
                .env
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
                .map(|(_, v)| std::ffi::OsString::from(v))
                .or_else(|| std::env::var_os("PATH"));
            windows_shim(&spec.program, path_var.as_deref())
        };
        #[cfg(not(windows))]
        let resolved: Option<PathBuf> = None;
        let mut command = Command::new(resolved.as_deref().unwrap_or(&spec.program));
        command.args(&spec.args).current_dir(&spec.cwd);
        command.env_clear();
        for (name, value) in output::filtered_env(spec.env_policy, std::env::vars_os()) {
            command.env(name, value);
        }
        command.envs(spec.env.iter().map(|(k, v)| (k, v)));
        command.stdin(match spec.stdin {
            Input::Null => Stdio::null(),
            Input::Piped => Stdio::piped(),
        });
        command.stdout(match spec.stdout {
            OutputMode::Null => Stdio::null(),
            OutputMode::Piped | OutputMode::Capture { .. } => Stdio::piped(),
        });
        command.stderr(Stdio::piped());
        platform::prepare(&mut command);

        let mut child = command.spawn().map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                SpawnError::NotFound {
                    program: program.clone(),
                }
            } else {
                SpawnError::Spawn {
                    program: program.clone(),
                    source,
                }
            }
        })?;
        let tree = match platform::Tree::adopt(&child) {
            Ok(tree) => tree,
            Err(err) => {
                // Fail closed: a process we cannot own is not left running.
                let _ = child.kill();
                let _ = child.wait();
                return Err(SpawnError::Containment {
                    program,
                    message: err.to_string(),
                });
            }
        };

        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let shared = Arc::new(Shared {
            pid: child.id(),
            owner: spec.owner.clone(),
            state: Mutex::new(State {
                reaped: false,
                kill_reason: None,
                kill_at: spec.deadline.map(|d| Instant::now() + d),
                report: None,
            }),
            changed: Condvar::new(),
            tree,
            stderr: Arc::clone(&stderr_tail),
            waker,
        });

        // Readers: always drain, never grow without bound.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let mut readers = 0;
        if spec.stderr == ErrorMode::Tail
            && let Some(err) = stderr.take()
        {
            readers += 1;
            let done = done_tx.clone();
            let (lines, max) = (spec.stderr_lines, spec.max_line_bytes);
            spawn_thread("proc-stderr", move || {
                output::drain_lines(err, &stderr_tail, lines, max);
                let _ = done.send(());
            });
        }
        let capture = Arc::new(Mutex::new((Vec::new(), false)));
        if let OutputMode::Capture { limit } = spec.stdout
            && let Some(out) = stdout.take()
        {
            readers += 1;
            let done = done_tx.clone();
            let capture = Arc::clone(&capture);
            spawn_thread("proc-stdout", move || {
                let (bytes, truncated) = output::capture(out, limit);
                *lock(&capture) = (bytes, truncated);
                let _ = done.send(());
            });
        }
        drop(done_tx);

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        lock(&self.registry).live.insert(id, Arc::clone(&shared));

        // Watchdog: deadlines and the forced kill after a graceful stop.
        {
            let shared = Arc::clone(&shared);
            spawn_thread("proc-watchdog", move || watchdog(&shared));
        }
        // Monitor: owns the child, waits, kills leftovers, reaps.
        {
            let shared = Arc::clone(&shared);
            let registry = Arc::clone(&self.registry);
            spawn_thread("proc-monitor", move || {
                let status = platform::wait_then_reap(&mut child, &shared);
                // Pipe readers finish once every writer is gone; an escaped
                // descendant could hold one open, so do not wait forever.
                let deadline = Instant::now() + Duration::from_millis(500);
                for _ in 0..readers {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if done_rx.recv_timeout(left).is_err() {
                        log::warn!("process {} left an output pipe open", shared.pid);
                        break;
                    }
                }
                let (stdout, stdout_truncated) = std::mem::take(&mut *lock(&capture));
                let stderr_tail = lock(&shared.stderr).iter().cloned().collect();
                // Leave the registry before publishing the report, so anyone
                // who has seen the report also sees the process as gone.
                lock(&registry).live.remove(&id);
                {
                    let mut state = lock(&shared.state);
                    let reason = state.kill_reason.unwrap_or(ExitReason::Exited);
                    state.report = Some(ExitReport {
                        reason,
                        code: status.as_ref().and_then(|s| s.code()),
                        success: status.as_ref().is_some_and(|s| s.success()),
                        status: status
                            .map_or_else(|| "unknown status".into(), |s| platform::describe(&s)),
                        stdout,
                        stdout_truncated,
                        stderr_tail,
                    });
                    shared.changed.notify_all();
                }
                if let Some(waker) = &shared.waker {
                    waker();
                }
            });
        }

        Ok(ProcessHandle {
            shared,
            stdin,
            stdout,
            stderr,
        })
    }

    /// Processes that have not been reaped yet.
    pub fn live(&self) -> Vec<(u32, Owner)> {
        lock(&self.registry)
            .live
            .values()
            .map(|s| (s.pid, s.owner.clone()))
            .collect()
    }

    /// Refuse new processes, kill every live tree and wait up to `timeout`
    /// for them to be reaped. Returns how many were still unreaped.
    pub fn shutdown(&self, timeout: Duration) -> usize {
        let live: Vec<_> = {
            let mut registry = lock(&self.registry);
            registry.closed = true;
            registry.live.values().cloned().collect()
        };
        for shared in &live {
            shared.kill(ExitReason::Killed);
        }
        let deadline = Instant::now() + timeout;
        live.iter()
            .filter(|s| wait_report(s, deadline).is_none())
            .count()
    }
}

/// A bare program name that is only installed as a `.cmd` or `.bat` shim
/// (npm installs `pyright-langserver` that way on Windows). `Command` looks
/// for `<name>.exe` only, so the shim is found here, in the absolute
/// entries of `PATH`; an `.exe` of the same name wins and is left to
/// `Command`. Arguments to a batch file are escaped by the standard
/// library, which refuses arguments it cannot pass safely.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_shim(program: &std::path::Path, path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let name = program.to_str()?;
    if program.components().count() != 1 || program.extension().is_some() {
        return None;
    }
    for dir in std::env::split_paths(path_var?).filter(|d| d.is_absolute()) {
        if dir.join(format!("{name}.exe")).is_file() {
            return None;
        }
        for ext in ["cmd", "bat"] {
            let candidate = dir.join(format!("{name}.{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn spawn_thread(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(err) = thread::Builder::new().name(name.into()).spawn(f) {
        log::error!("could not start {name} thread: {err}");
    }
}

fn watchdog(shared: &Shared) {
    let mut state = lock(&shared.state);
    loop {
        if state.reaped {
            return;
        }
        match state.kill_at {
            Some(at) if Instant::now() >= at => {
                if state.kill_reason.is_none() {
                    state.kill_reason = Some(ExitReason::DeadlineExceeded);
                }
                shared.tree.kill();
                state.kill_at = None;
            }
            Some(at) => {
                let wait = at.saturating_duration_since(Instant::now());
                state = shared
                    .changed
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
            None => {
                state = shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(|p| p.into_inner());
            }
        }
    }
}

fn wait_report(shared: &Shared, deadline: Instant) -> Option<ExitReport> {
    let mut state = lock(&shared.state);
    loop {
        if let Some(report) = &state.report {
            return Some(report.clone());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        state = shared
            .changed
            .wait_timeout(state, left)
            .unwrap_or_else(|p| p.into_inner())
            .0;
    }
}

/// A running (or finished) supervised process. Dropping it kills the tree
/// without waiting.
#[derive(Debug)]
pub struct ProcessHandle {
    shared: Arc<Shared>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
}

impl ProcessHandle {
    pub fn pid(&self) -> u32 {
        self.shared.pid
    }

    pub fn owner(&self) -> &Owner {
        &self.shared.owner
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    /// Standard error, when spawned with [`ErrorMode::Piped`].
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.stderr.take()
    }

    /// Kill the whole tree now. Does not wait.
    pub fn kill(&self) {
        self.shared.kill(ExitReason::Killed);
    }

    /// Ask the tree to stop (SIGTERM on Unix) and kill it after `grace`.
    /// Does not wait. On Windows there is no polite signal, so the tree is
    /// killed after `grace`; protocol-level shutdown should come first.
    pub fn terminate(&self, grace: Duration) {
        self.shared.terminate(grace);
    }

    /// The exit report, once the process has been reaped.
    pub fn try_report(&self) -> Option<ExitReport> {
        lock(&self.shared.state).report.clone()
    }

    pub fn is_finished(&self) -> bool {
        self.try_report().is_some()
    }

    /// Block until the process is reaped or `timeout` passes. Not for UI
    /// threads.
    pub fn wait_timeout(&self, timeout: Duration) -> Option<ExitReport> {
        wait_report(&self.shared, Instant::now() + timeout)
    }

    /// Redacted stderr tail so far.
    pub fn stderr_tail(&self) -> Vec<String> {
        lock(&self.shared.stderr).iter().cloned().collect()
    }

    /// A read-only view for background threads that need to wait for the
    /// exit report (for example a protocol reader after end of stream).
    pub fn watcher(&self) -> ExitWatcher {
        ExitWatcher {
            shared: Arc::clone(&self.shared),
        }
    }
}

/// Waits for a process's exit report without owning it.
#[derive(Debug, Clone)]
pub struct ExitWatcher {
    shared: Arc<Shared>,
}

impl ExitWatcher {
    pub fn wait_timeout(&self, timeout: Duration) -> Option<ExitReport> {
        wait_report(&self.shared, Instant::now() + timeout)
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        if !self.is_finished() {
            self.kill();
        }
    }
}

#[cfg(test)]
mod shim_tests {
    use super::windows_shim;
    use std::path::Path;

    #[test]
    fn a_cmd_shim_is_found_and_an_exe_wins() {
        let dir = std::env::temp_dir().join(format!("ide-process-shim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = dir.join("a");
        let second = dir.join("b");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("server.cmd"), "").unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(
            windows_shim(Path::new("server"), Some(&path)),
            Some(second.join("server.cmd"))
        );
        // An .exe earlier on PATH is left to `Command`.
        std::fs::write(first.join("server.exe"), "").unwrap();
        assert_eq!(windows_shim(Path::new("server"), Some(&path)), None);
        // Paths, names with an extension and relative PATH entries are
        // never resolved here.
        assert_eq!(windows_shim(&second.join("server"), Some(&path)), None);
        assert_eq!(windows_shim(Path::new("server.cmd"), Some(&path)), None);
        let relative = std::ffi::OsString::from("b");
        assert_eq!(windows_shim(Path::new("server"), Some(&relative)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
