//! One debug session: the DAP state machine and the debugger state it
//! observes.
//!
//! Sequencing follows the specification: `initialize`, then `launch` (or
//! `attach`); when the adapter sends `initialized`, breakpoints and
//! exception filters are sent and then `configurationDone`. Events may
//! arrive before the responses they relate to; responses may arrive in any
//! order, late (after a timeout) or twice, and only the first answer to a
//! request that is still pending is used.
//!
//! Everything the debugger shows about a stop (threads, frames, scopes,
//! variables, watch results) is tagged with the *suspend generation*,
//! which changes on every stop and every resume; answers for an older
//! generation are dropped. Variables and watches are only requested on an
//! explicit user action.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ide_process::framing::FrameLimits;
use ide_process::{Owner, Supervisor};
use serde_json::{Value, json};

use crate::connection::{AdapterCommand, Connection, ConnectionError, Incoming, Waker};
use crate::protocol::Message;

/// Finite limits for one session. Tests inject tiny ones.
#[derive(Debug, Clone)]
pub struct Limits {
    pub frame: FrameLimits,
    /// Messages queued in each direction.
    pub queue: usize,
    /// Messages handled per [`Session::poll`]; the rest wait for the next.
    pub messages_per_poll: usize,
    /// Inspection requests (frames, scopes, variables, evaluation) are
    /// refused while this many requests await an answer.
    pub max_pending: usize,
    pub request_timeout: Duration,
    /// For `initialize`, `launch`/`attach` and `configurationDone`.
    pub launch_timeout: Duration,
    /// Frames asked for per `stackTrace` page, and kept in all.
    pub frames_page: usize,
    pub max_frames: usize,
    /// Variables kept per expanded node, and expanded nodes in all.
    pub max_variables: usize,
    pub max_expanded: usize,
    pub max_watches: usize,
    pub max_breakpoints_per_source: usize,
    pub console_lines: usize,
    pub console_line_bytes: usize,
    /// Between asking politely and killing the adapter's process tree.
    pub stop_grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            frame: FrameLimits {
                max_body_bytes: 16 * 1024 * 1024,
                ..FrameLimits::default()
            },
            queue: 256,
            messages_per_poll: 256,
            max_pending: 64,
            request_timeout: Duration::from_secs(10),
            launch_timeout: Duration::from_secs(60),
            frames_page: 20,
            max_frames: 200,
            max_variables: 200,
            max_expanded: 256,
            max_watches: 32,
            max_breakpoints_per_source: 256,
            console_lines: 2_000,
            console_line_bytes: 4_096,
            stop_grace: Duration::from_secs(3),
        }
    }
}

/// `launch` starts the program; `attach` is refused by the host for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    Launch,
    Attach,
}

/// What a language provider decided: the adapter and its own arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchSpec {
    pub adapter: AdapterCommand,
    /// `adapterID` for `initialize` (for example `lldb-dap`, `debugpy`).
    pub adapter_id: String,
    pub request: RequestKind,
    /// The adapter-specific `launch`/`attach` arguments.
    pub arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    /// The adapter is starting; `initialize` was sent.
    Launching,
    /// `launch` was sent; waiting for the adapter's `initialized`.
    Initializing,
    /// Breakpoints and `configurationDone` are being sent.
    Configuring,
    Running,
    Stopped,
    /// Asked to end; waiting for the adapter.
    Terminating,
    Ended,
    Failed(String),
}

impl SessionState {
    pub fn is_live(&self) -> bool {
        !matches!(self, SessionState::Ended | SessionState::Failed(_))
    }

    pub fn label(&self) -> String {
        match self {
            SessionState::Launching => "starting".into(),
            SessionState::Initializing => "launching".into(),
            SessionState::Configuring => "configuring".into(),
            SessionState::Running => "running".into(),
            SessionState::Stopped => "paused".into(),
            SessionState::Terminating => "stopping".into(),
            SessionState::Ended => "ended".into(),
            SessionState::Failed(message) => format!("failed: {message}"),
        }
    }
}

/// Adapter capabilities this client uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub configuration_done: bool,
    pub terminate: bool,
    pub exception_info: bool,
    pub evaluate_for_hovers: bool,
    /// Exception filters, with whether each is on by default.
    pub exception_filters: Vec<(String, String, bool)>,
    pub delayed_stack_trace_loading: bool,
}

impl Capabilities {
    fn from_body(body: &Value) -> Self {
        let flag = |name: &str| body.get(name).and_then(Value::as_bool).unwrap_or(false);
        Self {
            configuration_done: flag("supportsConfigurationDoneRequest"),
            terminate: flag("supportsTerminateRequest"),
            exception_info: flag("supportsExceptionInfoRequest"),
            evaluate_for_hovers: flag("supportsEvaluateForHovers"),
            delayed_stack_trace_loading: flag("supportsDelayedStackTraceLoading"),
            exception_filters: body
                .get("exceptionBreakpointFilters")
                .and_then(Value::as_array)
                .map(|filters| {
                    filters
                        .iter()
                        .filter_map(|f| {
                            Some((
                                f.get("filter")?.as_str()?.to_owned(),
                                f.get("label")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                f.get("default").and_then(Value::as_bool).unwrap_or(false),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Breakpoint {
    /// The line asked for (1-based).
    pub line: u32,
    /// The adapter's id, for later `breakpoint` events.
    pub id: Option<i64>,
    pub verified: bool,
    /// Where the adapter actually put it, if elsewhere.
    pub actual_line: Option<u32>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopInfo {
    pub reason: String,
    pub thread: Option<i64>,
    pub description: Option<String>,
    pub text: Option<String>,
    pub all_threads: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub id: i64,
    pub name: String,
    pub path: Option<PathBuf>,
    /// Source name when there is no path (for example generated code).
    pub source_name: Option<String>,
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub name: String,
    pub reference: i64,
    /// Fetching it may be slow; never fetched automatically.
    pub expensive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variable {
    pub name: String,
    pub value: String,
    pub type_name: Option<String>,
    /// Non-zero: it has children that can be expanded.
    pub reference: i64,
    /// The adapter marks it lazy: showing it would run code (a getter).
    pub lazy: bool,
}

/// Children of one expanded node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Children {
    Loading,
    Loaded {
        items: Vec<Variable>,
        /// More existed than [`Limits::max_variables`].
        truncated: bool,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExceptionInfo {
    pub id: String,
    pub description: Option<String>,
    pub break_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchResult {
    /// Not evaluated in this stop (evaluation is explicit).
    NotEvaluated,
    Pending,
    Value {
        value: String,
        type_name: Option<String>,
        reference: i64,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watch {
    pub id: u64,
    pub expression: String,
    pub result: WatchResult,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleLine {
    pub category: String,
    pub text: String,
}

/// Where an observed value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provenance {
    pub suspend: u64,
    pub thread: Option<i64>,
    pub frame: i64,
    pub scope: String,
    /// Dotted path from the scope (`self.items`).
    pub path: String,
}

/// A value the adapter reported in a `variables` answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedValue {
    pub name: String,
    pub value: String,
    pub type_name: Option<String>,
    pub provenance: Provenance,
    /// Read without running debuggee code as far as the protocol tells:
    /// from a scope the adapter does not mark expensive and not marked
    /// lazy. Watch and evaluate results are never in a snapshot.
    pub safe_inspection: bool,
}

/// A read-only view of one stop, for consumers other than the UI (the
/// predictive debugger, AI tools). It holds only what was observed; it
/// never triggers requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopSnapshot {
    pub suspend: u64,
    pub stop: StopInfo,
    pub thread: Option<i64>,
    pub frames: Vec<Frame>,
    pub selected_frame: Option<i64>,
    pub values: Vec<ObservedValue>,
}

/// Something the owner should act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    /// State to redraw changed.
    Changed,
    /// The selected frame is at this source position (1-based line).
    Location {
        path: PathBuf,
        line: u32,
        column: u32,
    },
    Ended,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
enum Pending {
    Initialize,
    Start,
    SetBreakpoints { path: PathBuf, lines: Vec<u32> },
    SetExceptionBreakpoints,
    ConfigurationDone,
    Threads,
    StackTrace { suspend: u64, start: usize },
    Scopes { suspend: u64, frame: i64 },
    Variables { suspend: u64, reference: i64 },
    Evaluate { suspend: u64, watch: u64 },
    ExceptionInfo { suspend: u64 },
    Resume,
    Pause,
    Terminate,
    Disconnect,
}

#[derive(Debug)]
struct Outstanding {
    what: Pending,
    deadline: Instant,
}

/// One debug session.
#[derive(Debug)]
pub struct Session {
    connection: Connection,
    limits: Limits,
    request: RequestKind,
    arguments: Value,
    state: SessionState,
    capabilities: Capabilities,
    pending: HashMap<i64, Outstanding>,
    initialized: bool,
    launched: bool,
    configured: bool,
    stop_requested: bool,
    /// After this, the process tree is killed.
    kill_at: Option<Instant>,
    /// When to move from `terminate` to `disconnect`.
    disconnect_at: Option<Instant>,
    suspend: u64,
    breakpoints: BTreeMap<PathBuf, Vec<Breakpoint>>,
    threads: Vec<Thread>,
    stop: Option<StopInfo>,
    frames: Vec<Frame>,
    total_frames: Option<usize>,
    selected_frame: Option<i64>,
    scopes: Vec<Scope>,
    children: HashMap<i64, Children>,
    /// variablesReference → (scope name, dotted path), for provenance.
    origins: HashMap<i64, (String, String)>,
    exception: Option<ExceptionInfo>,
    watches: Vec<Watch>,
    next_watch: u64,
    console: VecDeque<ConsoleLine>,
    console_dropped: u64,
    exit_code: Option<i64>,
    debuggee_pid: Option<u32>,
    refused_reverse: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    #[error("{0}")]
    Invalid(String),
}

fn s(value: &Value, name: &str) -> Option<String> {
    value.get(name).and_then(Value::as_str).map(str::to_owned)
}

fn u(value: &Value, name: &str) -> Option<u32> {
    value
        .get(name)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

fn truncate(mut text: String, limit: usize) -> String {
    if text.len() > limit {
        let mut end = limit;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
    }
    text
}

impl Session {
    /// Start the adapter and send `initialize`. The caller has checked
    /// workspace trust and refused requests it does not support.
    pub fn start(
        spec: &LaunchSpec,
        owner: Owner,
        supervisor: &Supervisor,
        limits: Limits,
        waker: Option<Waker>,
        breakpoints: &BTreeMap<PathBuf, Vec<u32>>,
    ) -> Result<Self, SessionError> {
        let connection = Connection::spawn(
            &spec.adapter,
            owner,
            supervisor,
            limits.frame,
            limits.queue,
            waker,
        )?;
        let mut session = Self {
            connection,
            request: spec.request,
            arguments: spec.arguments.clone(),
            state: SessionState::Launching,
            capabilities: Capabilities::default(),
            pending: HashMap::new(),
            initialized: false,
            launched: false,
            configured: false,
            stop_requested: false,
            kill_at: None,
            disconnect_at: None,
            suspend: 0,
            breakpoints: breakpoints
                .iter()
                .map(|(path, lines)| {
                    (
                        path.clone(),
                        lines
                            .iter()
                            .take(limits.max_breakpoints_per_source)
                            .map(|&line| Breakpoint {
                                line,
                                id: None,
                                verified: false,
                                actual_line: None,
                                message: None,
                            })
                            .collect(),
                    )
                })
                .collect(),
            limits,
            threads: Vec::new(),
            stop: None,
            frames: Vec::new(),
            total_frames: None,
            selected_frame: None,
            scopes: Vec::new(),
            children: HashMap::new(),
            origins: HashMap::new(),
            exception: None,
            watches: Vec::new(),
            next_watch: 1,
            console: VecDeque::new(),
            console_dropped: 0,
            exit_code: None,
            debuggee_pid: None,
            refused_reverse: Vec::new(),
        };
        let arguments = json!({
            "clientID": "axiom",
            "clientName": "Sorite",
            "adapterID": spec.adapter_id,
            "locale": "en",
            "linesStartAt1": true,
            "columnsStartAt1": true,
            "pathFormat": "path",
            "supportsVariableType": true,
            "supportsVariablePaging": false,
            "supportsRunInTerminalRequest": false,
            "supportsStartDebuggingRequest": false,
            "supportsMemoryReferences": false,
            "supportsProgressReporting": false,
            "supportsInvalidatedEvent": false,
            "supportsMemoryEvent": false,
            "supportsArgsCanBeInterpretedByShell": false,
        });
        session.send("initialize", arguments, Pending::Initialize)?;
        Ok(session)
    }

    // ---- reading state -------------------------------------------------

    pub fn state(&self) -> &SessionState {
        &self.state
    }
    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }
    pub fn suspend_generation(&self) -> u64 {
        self.suspend
    }
    pub fn breakpoints(&self) -> &BTreeMap<PathBuf, Vec<Breakpoint>> {
        &self.breakpoints
    }
    pub fn threads(&self) -> &[Thread] {
        &self.threads
    }
    pub fn stop_info(&self) -> Option<&StopInfo> {
        self.stop.as_ref()
    }
    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }
    /// More frames than shown exist.
    pub fn more_frames(&self) -> bool {
        let len = self.frames.len();
        if len == 0 || len >= self.limits.max_frames {
            return false;
        }
        match self.total_frames {
            Some(total) => total > len,
            // Unknown total: a full last page may have more after it.
            None => len.is_multiple_of(self.limits.frames_page),
        }
    }
    pub fn selected_frame(&self) -> Option<i64> {
        self.selected_frame
    }
    pub fn scopes(&self) -> &[Scope] {
        &self.scopes
    }
    pub fn children(&self, reference: i64) -> Option<&Children> {
        self.children.get(&reference)
    }
    pub fn exception(&self) -> Option<&ExceptionInfo> {
        self.exception.as_ref()
    }
    pub fn watches(&self) -> &[Watch] {
        &self.watches
    }
    pub fn console(&self) -> impl Iterator<Item = &ConsoleLine> {
        self.console.iter()
    }
    pub fn console_dropped(&self) -> u64 {
        self.console_dropped
    }
    pub fn exit_code(&self) -> Option<i64> {
        self.exit_code
    }
    pub fn adapter_pid(&self) -> u32 {
        self.connection.pid()
    }
    /// The debuggee's process id, if the adapter reported it.
    pub fn debuggee_pid(&self) -> Option<u32> {
        self.debuggee_pid
    }
    /// Reverse requests the adapter sent and this client refused.
    pub fn refused_requests(&self) -> &[String] {
        &self.refused_reverse
    }
    pub fn pending_requests(&self) -> usize {
        self.pending.len()
    }

    /// What was observed in the current stop.
    pub fn snapshot(&self) -> Option<StopSnapshot> {
        if self.state != SessionState::Stopped {
            return None;
        }
        let stop = self.stop.clone()?;
        let frame = self.selected_frame?;
        let mut values = Vec::new();
        let mut stack: Vec<(i64, bool)> = self
            .scopes
            .iter()
            .map(|scope| (scope.reference, !scope.expensive))
            .collect();
        while let Some((reference, safe)) = stack.pop() {
            let Some(Children::Loaded { items, .. }) = self.children.get(&reference) else {
                continue;
            };
            let (scope, path) = self.origins.get(&reference).cloned().unwrap_or_default();
            for item in items {
                let item_path = if path.is_empty() {
                    item.name.clone()
                } else {
                    format!("{path}.{}", item.name)
                };
                values.push(ObservedValue {
                    name: item.name.clone(),
                    value: item.value.clone(),
                    type_name: item.type_name.clone(),
                    provenance: Provenance {
                        suspend: self.suspend,
                        thread: self.current_thread(),
                        frame,
                        scope: scope.clone(),
                        path: item_path,
                    },
                    safe_inspection: safe && !item.lazy,
                });
                if item.reference > 0 {
                    stack.push((item.reference, safe && !item.lazy));
                }
            }
        }
        Some(StopSnapshot {
            suspend: self.suspend,
            thread: self.current_thread(),
            stop,
            frames: self.frames.clone(),
            selected_frame: self.selected_frame,
            values,
        })
    }

    fn current_thread(&self) -> Option<i64> {
        self.stop
            .as_ref()
            .and_then(|s| s.thread)
            .or_else(|| self.threads.first().map(|t| t.id))
    }

    // ---- requests ------------------------------------------------------

    fn send(&mut self, command: &str, arguments: Value, what: Pending) -> Result<(), SessionError> {
        // Only inspection is bounded this way; protocol steps (configuring,
        // resuming, ending) are never refused.
        let inspection = matches!(
            what,
            Pending::StackTrace { .. }
                | Pending::Scopes { .. }
                | Pending::Variables { .. }
                | Pending::Evaluate { .. }
                | Pending::Threads
                | Pending::ExceptionInfo { .. }
        );
        if inspection && self.pending.len() >= self.limits.max_pending {
            return Err(SessionError::Invalid(
                "too many debugger requests are waiting; try again".into(),
            ));
        }
        let timeout = match what {
            Pending::Initialize | Pending::Start | Pending::ConfigurationDone => {
                self.limits.launch_timeout
            }
            _ => self.limits.request_timeout,
        };
        match self.connection.request(command, arguments) {
            Ok(seq) => {
                self.pending.insert(
                    seq,
                    Outstanding {
                        what,
                        deadline: Instant::now() + timeout,
                    },
                );
                Ok(())
            }
            Err(err) => {
                self.fail(err.to_string());
                Err(err.into())
            }
        }
    }

    fn require_stopped(&self) -> Result<i64, SessionError> {
        if self.state != SessionState::Stopped {
            return Err(SessionError::Invalid("the program is not paused".into()));
        }
        self.current_thread()
            .ok_or_else(|| SessionError::Invalid("no thread is stopped".into()))
    }

    /// Replace the breakpoints of one source (1-based lines).
    pub fn set_breakpoints(&mut self, path: &Path, lines: &[u32]) -> Result<(), SessionError> {
        let mut lines: Vec<u32> = lines.to_vec();
        lines.sort_unstable();
        lines.dedup();
        lines.truncate(self.limits.max_breakpoints_per_source);
        let entries: Vec<Breakpoint> = lines
            .iter()
            .map(|&line| {
                // Keep what the adapter said about lines that stay.
                self.breakpoints
                    .get(path)
                    .and_then(|old| old.iter().find(|b| b.line == line).cloned())
                    .unwrap_or(Breakpoint {
                        line,
                        id: None,
                        verified: false,
                        actual_line: None,
                        message: None,
                    })
            })
            .collect();
        if entries.is_empty() {
            self.breakpoints.remove(path);
        } else {
            self.breakpoints.insert(path.to_owned(), entries);
        }
        if self.initialized && self.state.is_live() && self.state != SessionState::Terminating {
            self.send_breakpoints(path.to_owned(), lines)?;
        }
        Ok(())
    }

    fn send_breakpoints(&mut self, path: PathBuf, lines: Vec<u32>) -> Result<(), SessionError> {
        let arguments = json!({
            "source": {
                "path": path.to_string_lossy(),
                "name": path.file_name().map(|n| n.to_string_lossy().into_owned()),
            },
            "breakpoints": lines.iter().map(|l| json!({ "line": l })).collect::<Vec<_>>(),
            "sourceModified": false,
        });
        self.send(
            "setBreakpoints",
            arguments,
            Pending::SetBreakpoints { path, lines },
        )
    }

    fn resume_with(&mut self, command: &str) -> Result<(), SessionError> {
        let thread = self.require_stopped()?;
        self.send(command, json!({ "threadId": thread }), Pending::Resume)?;
        // The client may assume the program runs once it asked.
        self.resumed();
        Ok(())
    }

    pub fn continue_(&mut self) -> Result<(), SessionError> {
        self.resume_with("continue")
    }
    pub fn step_over(&mut self) -> Result<(), SessionError> {
        self.resume_with("next")
    }
    pub fn step_in(&mut self) -> Result<(), SessionError> {
        self.resume_with("stepIn")
    }
    pub fn step_out(&mut self) -> Result<(), SessionError> {
        self.resume_with("stepOut")
    }

    pub fn pause(&mut self) -> Result<(), SessionError> {
        if self.state != SessionState::Running {
            return Err(SessionError::Invalid("the program is not running".into()));
        }
        let thread = self.threads.first().map_or(0, |t| t.id);
        self.send("pause", json!({ "threadId": thread }), Pending::Pause)
    }

    /// Show another frame of the stopped thread.
    pub fn select_frame(&mut self, frame: i64) -> Result<Vec<SessionEvent>, SessionError> {
        self.require_stopped()?;
        if !self.frames.iter().any(|f| f.id == frame) {
            return Err(SessionError::Invalid("that frame is gone".into()));
        }
        if self.selected_frame == Some(frame) {
            return Ok(Vec::new());
        }
        Ok(self.choose_frame(frame))
    }

    fn choose_frame(&mut self, frame: i64) -> Vec<SessionEvent> {
        self.selected_frame = Some(frame);
        self.scopes.clear();
        self.children.clear();
        self.origins.clear();
        for watch in &mut self.watches {
            watch.result = WatchResult::NotEvaluated;
        }
        let suspend = self.suspend;
        let _ = self.send(
            "scopes",
            json!({ "frameId": frame }),
            Pending::Scopes { suspend, frame },
        );
        let mut events = vec![SessionEvent::Changed];
        if let Some(f) = self.frames.iter().find(|f| f.id == frame)
            && let Some(path) = &f.path
        {
            events.push(SessionEvent::Location {
                path: path.clone(),
                line: f.line,
                column: f.column,
            });
        }
        events
    }

    /// Load the next page of frames.
    pub fn load_more_frames(&mut self) -> Result<(), SessionError> {
        let thread = self.require_stopped()?;
        if !self.more_frames() {
            return Ok(());
        }
        let start = self.frames.len();
        self.request_frames(thread, start)
    }

    fn request_frames(&mut self, thread: i64, start: usize) -> Result<(), SessionError> {
        let suspend = self.suspend;
        self.send(
            "stackTrace",
            json!({ "threadId": thread, "startFrame": start, "levels": self.limits.frames_page }),
            Pending::StackTrace { suspend, start },
        )
    }

    /// Fetch the children of a scope or variable (explicit user action).
    pub fn expand(&mut self, reference: i64) -> Result<(), SessionError> {
        self.require_stopped()?;
        if reference <= 0 || self.children.contains_key(&reference) {
            return Ok(());
        }
        if self.children.len() >= self.limits.max_expanded {
            return Err(SessionError::Invalid(
                "too many expanded values; collapse some first".into(),
            ));
        }
        let suspend = self.suspend;
        self.send(
            "variables",
            json!({ "variablesReference": reference }),
            Pending::Variables { suspend, reference },
        )?;
        self.children.insert(reference, Children::Loading);
        Ok(())
    }

    pub fn collapse(&mut self, reference: i64) {
        self.children.remove(&reference);
    }

    /// Add a watch expression. It is evaluated only by
    /// [`Session::evaluate_watch`]; evaluating may run debuggee code.
    pub fn add_watch(&mut self, expression: &str) -> Result<u64, SessionError> {
        let expression = expression.trim();
        if expression.is_empty() {
            return Err(SessionError::Invalid("the expression is empty".into()));
        }
        if self.watches.len() >= self.limits.max_watches {
            return Err(SessionError::Invalid("too many watch expressions".into()));
        }
        let id = self.next_watch;
        self.next_watch += 1;
        self.watches.push(Watch {
            id,
            expression: truncate(expression.to_owned(), 1_000),
            result: WatchResult::NotEvaluated,
        });
        Ok(id)
    }

    pub fn remove_watch(&mut self, id: u64) {
        self.watches.retain(|w| w.id != id);
    }

    /// Evaluate one watch in the selected frame. Explicit user action
    /// only: the expression can call functions with side effects.
    pub fn evaluate_watch(&mut self, id: u64) -> Result<(), SessionError> {
        self.require_stopped()?;
        let frame = self
            .selected_frame
            .ok_or_else(|| SessionError::Invalid("no frame is selected".into()))?;
        let expression = self
            .watches
            .iter()
            .find(|w| w.id == id)
            .map(|w| w.expression.clone())
            .ok_or_else(|| SessionError::Invalid("unknown watch".into()))?;
        let suspend = self.suspend;
        self.send(
            "evaluate",
            json!({ "expression": expression, "frameId": frame, "context": "watch" }),
            Pending::Evaluate { suspend, watch: id },
        )?;
        if let Some(w) = self.watches.iter_mut().find(|w| w.id == id) {
            w.result = WatchResult::Pending;
        }
        Ok(())
    }

    /// End the session: `terminate` if the adapter supports it, then
    /// `disconnect` (ending the debuggee), then the process tree is killed
    /// if it is still there after the grace period.
    pub fn stop(&mut self) {
        if !self.state.is_live() || self.stop_requested {
            return;
        }
        self.stop_requested = true;
        self.state = SessionState::Terminating;
        let started = self.launched && self.configured;
        if started && self.capabilities.terminate {
            let _ = self.send("terminate", json!({}), Pending::Terminate);
            self.disconnect_at = Some(Instant::now() + self.limits.stop_grace);
        } else {
            self.disconnect();
        }
    }

    fn disconnect(&mut self) {
        self.disconnect_at = None;
        if self.kill_at.is_some() {
            return;
        }
        let _ = self.send(
            "disconnect",
            json!({ "restart": false, "terminateDebuggee": true }),
            Pending::Disconnect,
        );
        self.kill_at = Some(Instant::now() + self.limits.stop_grace);
    }

    /// Kill the adapter's process tree now (trust revoked, application
    /// closing).
    pub fn kill(&mut self) {
        self.connection.kill();
        if self.state.is_live() {
            self.state = SessionState::Ended;
        }
    }

    fn fail(&mut self, message: String) {
        if self.state.is_live() {
            self.state = SessionState::Failed(message);
        }
        self.connection.terminate(self.limits.stop_grace);
    }

    fn resumed(&mut self) {
        self.suspend += 1;
        self.state = SessionState::Running;
        self.stop = None;
        self.frames.clear();
        self.total_frames = None;
        self.selected_frame = None;
        self.scopes.clear();
        self.children.clear();
        self.origins.clear();
        self.exception = None;
        for watch in &mut self.watches {
            watch.result = WatchResult::NotEvaluated;
        }
    }

    // ---- the event loop --------------------------------------------------

    /// The next instant [`Session::poll`] has timed work.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|p| p.deadline)
            .chain(self.kill_at)
            .chain(self.disconnect_at)
            .min()
    }

    /// Handle what arrived and what timed out.
    pub fn poll(&mut self, now: Instant) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        let was = self.state.clone();
        for _ in 0..self.limits.messages_per_poll {
            let Ok(item) = self.connection.incoming.try_recv() else {
                break;
            };
            match item {
                Incoming::Message(message) => self.handle(message, &mut events),
                Incoming::Refused { command } => {
                    self.push_console(
                        "important",
                        format!("Refused the adapter's `{command}` request."),
                    );
                    self.refused_reverse.push(command);
                    events.push(SessionEvent::Changed);
                }
                Incoming::Closed(reason) => self.closed(reason),
            }
        }
        self.timeouts(now);
        if self.disconnect_at.is_some_and(|at| now >= at) {
            self.disconnect();
        }
        if self.kill_at.is_some_and(|at| now >= at) {
            self.kill_at = None;
            self.connection.kill();
            if self.state.is_live() {
                self.state = SessionState::Ended;
            }
        }
        if self.state != was {
            events.push(SessionEvent::Changed);
            match &self.state {
                SessionState::Ended => events.push(SessionEvent::Ended),
                SessionState::Failed(message) => events.push(SessionEvent::Failed(message.clone())),
                _ => {}
            }
        }
        events
    }

    fn timeouts(&mut self, now: Instant) {
        let expired: Vec<i64> = self
            .pending
            .iter()
            .filter(|(_, p)| now >= p.deadline)
            .map(|(seq, _)| *seq)
            .collect();
        for seq in expired {
            let Some(outstanding) = self.pending.remove(&seq) else {
                continue;
            };
            let message = "the debug adapter did not answer in time".to_owned();
            match outstanding.what {
                Pending::Initialize | Pending::Start | Pending::ConfigurationDone => {
                    self.fail(message);
                }
                Pending::Variables { suspend, reference } if suspend == self.suspend => {
                    self.children.insert(reference, Children::Failed(message));
                }
                Pending::Evaluate { suspend, watch } if suspend == self.suspend => {
                    self.set_watch(watch, WatchResult::Error(message));
                }
                Pending::Terminate => self.disconnect(),
                Pending::Disconnect => {
                    self.connection.kill();
                }
                _ => {}
            }
        }
    }

    fn closed(&mut self, reason: Option<String>) {
        self.pending.clear();
        self.kill_at = None;
        self.disconnect_at = None;
        if !self.state.is_live() {
            return;
        }
        // The adapter's tree goes with it.
        self.connection.terminate(self.limits.stop_grace);
        let ending = self.stop_requested || self.exit_code.is_some();
        match reason {
            None if ending => self.state = SessionState::Ended,
            None => {
                let tail = self.connection.stderr_tail();
                let detail = tail.last().map(|l| format!(": {l}")).unwrap_or_default();
                self.state =
                    SessionState::Failed(format!("the debug adapter stopped unexpectedly{detail}"));
            }
            Some(reason) => {
                self.state = SessionState::Failed(format!(
                    "the debug adapter's output is invalid ({reason})"
                ));
            }
        }
    }

    fn handle(&mut self, message: Message, events: &mut Vec<SessionEvent>) {
        match message {
            Message::Response {
                request_seq,
                success,
                message,
                body,
                command,
                ..
            } => {
                // Unknown, timed-out or duplicate answers are ignored.
                let Some(outstanding) = self.pending.remove(&request_seq) else {
                    log::debug!("ignoring an answer to `{command}` ({request_seq})");
                    return;
                };
                let error = (!success).then(|| {
                    message
                        .or_else(|| {
                            body.pointer("/error/format")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| format!("`{command}` failed"))
                });
                self.answer(outstanding.what, error, &body, events);
            }
            Message::Event { event, body, .. } => self.event(&event, &body, events),
            Message::Request { .. } => {}
        }
        events.push(SessionEvent::Changed);
    }

    fn answer(
        &mut self,
        what: Pending,
        error: Option<String>,
        body: &Value,
        events: &mut Vec<SessionEvent>,
    ) {
        match what {
            Pending::Initialize => {
                if let Some(error) = error {
                    return self.fail(format!("the debug adapter refused to start: {error}"));
                }
                self.capabilities = Capabilities::from_body(body);
                self.state = SessionState::Initializing;
                let command = match self.request {
                    RequestKind::Launch => "launch",
                    RequestKind::Attach => "attach",
                };
                let arguments = self.arguments.clone();
                let _ = self.send(command, arguments, Pending::Start);
            }
            Pending::Start => match error {
                Some(error) => self.fail(format!("the program could not be started: {error}")),
                None => {
                    self.launched = true;
                    self.maybe_running();
                }
            },
            Pending::ConfigurationDone => match error {
                Some(error) => self.fail(format!("the debugger could not be configured: {error}")),
                None => {
                    self.configured = true;
                    self.maybe_running();
                }
            },
            Pending::SetBreakpoints { path, lines } => {
                let Some(entries) = self.breakpoints.get_mut(&path) else {
                    return;
                };
                // Only apply the answer if these are still the lines asked.
                if entries.iter().map(|b| b.line).ne(lines.iter().copied()) {
                    return;
                }
                let reported = body
                    .get("breakpoints")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for (i, entry) in entries.iter_mut().enumerate() {
                    match (&error, reported.get(i)) {
                        (Some(error), _) => {
                            entry.verified = false;
                            entry.message = Some(error.clone());
                        }
                        (None, Some(b)) => {
                            entry.id = b.get("id").and_then(Value::as_i64);
                            entry.verified =
                                b.get("verified").and_then(Value::as_bool).unwrap_or(false);
                            entry.actual_line = u(b, "line").filter(|&l| l != entry.line);
                            entry.message = s(b, "message");
                        }
                        (None, None) => {
                            entry.verified = false;
                            entry.message = Some("the adapter did not report it".into());
                        }
                    }
                }
            }
            Pending::Threads => {
                if error.is_some() {
                    return;
                }
                self.threads = body
                    .get("threads")
                    .and_then(Value::as_array)
                    .map(|threads| {
                        threads
                            .iter()
                            .filter_map(|t| {
                                Some(Thread {
                                    id: t.get("id")?.as_i64()?,
                                    name: s(t, "name").unwrap_or_default(),
                                })
                            })
                            .take(1_000)
                            .collect()
                    })
                    .unwrap_or_default();
            }
            Pending::StackTrace { suspend, start } => {
                if suspend != self.suspend || self.state != SessionState::Stopped {
                    return;
                }
                if let Some(error) = error {
                    self.push_console("important", format!("Call stack unavailable: {error}"));
                    return;
                }
                if start != self.frames.len() {
                    return;
                }
                let room = self.limits.max_frames.saturating_sub(self.frames.len());
                let frames: Vec<Frame> = body
                    .get("stackFrames")
                    .and_then(Value::as_array)
                    .map(|frames| {
                        frames
                            .iter()
                            .filter_map(|f| {
                                let source = f.get("source");
                                Some(Frame {
                                    id: f.get("id")?.as_i64()?,
                                    name: truncate(s(f, "name").unwrap_or_default(), 500),
                                    path: source
                                        .and_then(|s| s.get("path"))
                                        .and_then(Value::as_str)
                                        .map(PathBuf::from)
                                        .filter(|p| p.is_absolute()),
                                    source_name: source.and_then(|src| s(src, "name")),
                                    line: u(f, "line").unwrap_or(0),
                                    column: u(f, "column").unwrap_or(0),
                                })
                            })
                            .take(room.min(self.limits.frames_page))
                            .collect()
                    })
                    .unwrap_or_default();
                self.total_frames = body
                    .get("totalFrames")
                    .and_then(Value::as_u64)
                    .and_then(|t| usize::try_from(t).ok());
                self.frames.extend(frames);
                if start == 0
                    && let Some(top) = self.frames.first().map(|f| f.id)
                {
                    events.extend(self.choose_frame(top));
                }
            }
            Pending::Scopes { suspend, frame } => {
                if suspend != self.suspend || self.selected_frame != Some(frame) || error.is_some()
                {
                    return;
                }
                self.scopes = body
                    .get("scopes")
                    .and_then(Value::as_array)
                    .map(|scopes| {
                        scopes
                            .iter()
                            .filter_map(|sc| {
                                Some(Scope {
                                    name: s(sc, "name")?,
                                    reference: sc.get("variablesReference")?.as_i64()?,
                                    expensive: sc
                                        .get("expensive")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false),
                                })
                            })
                            .take(32)
                            .collect()
                    })
                    .unwrap_or_default();
                for scope in &self.scopes {
                    self.origins
                        .insert(scope.reference, (scope.name.clone(), String::new()));
                }
            }
            Pending::Variables { suspend, reference } => {
                if suspend != self.suspend || !self.children.contains_key(&reference) {
                    return;
                }
                if let Some(error) = error {
                    self.children.insert(reference, Children::Failed(error));
                    return;
                }
                let all = body
                    .get("variables")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let truncated = all.len() > self.limits.max_variables;
                let items: Vec<Variable> = all
                    .iter()
                    .take(self.limits.max_variables)
                    .filter_map(|v| {
                        Some(Variable {
                            name: truncate(s(v, "name")?, 200),
                            value: truncate(s(v, "value").unwrap_or_default(), 2_000),
                            type_name: s(v, "type").map(|t| truncate(t, 200)),
                            reference: v
                                .get("variablesReference")
                                .and_then(Value::as_i64)
                                .unwrap_or(0),
                            lazy: v
                                .pointer("/presentationHint/lazy")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        })
                    })
                    .collect();
                let (scope, path) = self.origins.get(&reference).cloned().unwrap_or_default();
                for item in &items {
                    if item.reference > 0 {
                        let child = if path.is_empty() {
                            item.name.clone()
                        } else {
                            format!("{path}.{}", item.name)
                        };
                        self.origins
                            .entry(item.reference)
                            .or_insert((scope.clone(), child));
                    }
                }
                self.children
                    .insert(reference, Children::Loaded { items, truncated });
            }
            Pending::Evaluate { suspend, watch } => {
                if suspend != self.suspend {
                    return;
                }
                let result = match error {
                    Some(error) => WatchResult::Error(error),
                    None => WatchResult::Value {
                        value: truncate(s(body, "result").unwrap_or_default(), 2_000),
                        type_name: s(body, "type"),
                        reference: body
                            .get("variablesReference")
                            .and_then(Value::as_i64)
                            .unwrap_or(0),
                    },
                };
                self.set_watch(watch, result);
            }
            Pending::ExceptionInfo { suspend } => {
                if suspend != self.suspend || error.is_some() {
                    return;
                }
                self.exception = Some(ExceptionInfo {
                    id: s(body, "exceptionId").unwrap_or_default(),
                    description: s(body, "description").map(|d| truncate(d, 2_000)),
                    break_mode: s(body, "breakMode").unwrap_or_default(),
                });
            }
            Pending::Resume | Pending::Pause => {
                if let Some(error) = error {
                    self.push_console("important", error);
                }
            }
            Pending::Terminate => {
                if error.is_some() {
                    self.disconnect();
                }
            }
            Pending::SetExceptionBreakpoints => {}
            Pending::Disconnect => {
                // The adapter should now exit; give it the grace period.
                self.connection.terminate(self.limits.stop_grace);
            }
        }
    }

    fn set_watch(&mut self, id: u64, result: WatchResult) {
        if let Some(w) = self.watches.iter_mut().find(|w| w.id == id) {
            w.result = result;
        }
    }

    fn maybe_running(&mut self) {
        let done = self.launched
            && (self.configured || !self.capabilities.configuration_done)
            && self.initialized;
        if done
            && matches!(
                self.state,
                SessionState::Initializing | SessionState::Configuring
            )
        {
            self.state = SessionState::Running;
        }
    }

    fn configure(&mut self) {
        self.state = SessionState::Configuring;
        let sources: Vec<(PathBuf, Vec<u32>)> = self
            .breakpoints
            .iter()
            .map(|(path, entries)| (path.clone(), entries.iter().map(|b| b.line).collect()))
            .collect();
        for (path, lines) in sources {
            if self.send_breakpoints(path, lines).is_err() {
                return;
            }
        }
        if !self.capabilities.exception_filters.is_empty() {
            let filters: Vec<&str> = self
                .capabilities
                .exception_filters
                .iter()
                .filter(|(_, _, default)| *default)
                .map(|(f, _, _)| f.as_str())
                .collect();
            let _ = self.send(
                "setExceptionBreakpoints",
                json!({ "filters": filters }),
                Pending::SetExceptionBreakpoints,
            );
        }
        if self.capabilities.configuration_done {
            let _ = self.send("configurationDone", Value::Null, Pending::ConfigurationDone);
        } else {
            self.configured = true;
        }
        self.maybe_running();
    }

    fn event(&mut self, event: &str, body: &Value, events: &mut Vec<SessionEvent>) {
        match event {
            "initialized" => {
                if self.initialized || !self.state.is_live() {
                    return;
                }
                self.initialized = true;
                if !self.stop_requested {
                    self.configure();
                }
            }
            "stopped" => {
                if !self.state.is_live() || self.stop_requested {
                    return;
                }
                self.resumed();
                self.state = SessionState::Stopped;
                let stop = StopInfo {
                    reason: s(body, "reason").unwrap_or_else(|| "pause".into()),
                    thread: body.get("threadId").and_then(Value::as_i64),
                    description: s(body, "description"),
                    text: s(body, "text").map(|t| truncate(t, 2_000)),
                    all_threads: body
                        .get("allThreadsStopped")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                let reason = stop.reason.clone();
                self.stop = Some(stop);
                let suspend = self.suspend;
                let _ = self.send("threads", Value::Null, Pending::Threads);
                if let Some(thread) = self.current_thread() {
                    let _ = self.request_frames(thread, 0);
                    if reason == "exception" && self.capabilities.exception_info {
                        let _ = self.send(
                            "exceptionInfo",
                            json!({ "threadId": thread }),
                            Pending::ExceptionInfo { suspend },
                        );
                    }
                }
            }
            "continued" => {
                if self.state == SessionState::Stopped {
                    self.resumed();
                }
            }
            "thread" => {
                let id = body.get("threadId").and_then(Value::as_i64);
                match (s(body, "reason").as_deref(), id) {
                    (Some("started"), Some(id)) if !self.threads.iter().any(|t| t.id == id) => {
                        if self.threads.len() < 1_000 {
                            self.threads.push(Thread {
                                id,
                                name: format!("Thread {id}"),
                            });
                        }
                    }
                    (Some("exited"), Some(id)) => self.threads.retain(|t| t.id != id),
                    _ => {}
                }
            }
            "output" => {
                let category = s(body, "category").unwrap_or_else(|| "console".into());
                if category == "telemetry" {
                    return;
                }
                if let Some(output) = s(body, "output") {
                    for line in output.lines() {
                        self.push_console(&category, line.to_owned());
                    }
                }
            }
            "breakpoint" => {
                let Some(b) = body.get("breakpoint") else {
                    return;
                };
                let Some(id) = b.get("id").and_then(Value::as_i64) else {
                    return;
                };
                for entry in self.breakpoints.values_mut().flatten() {
                    if entry.id == Some(id) {
                        if s(body, "reason").as_deref() == Some("removed") {
                            entry.verified = false;
                            entry.id = None;
                        } else {
                            entry.verified =
                                b.get("verified").and_then(Value::as_bool).unwrap_or(false);
                            entry.actual_line = u(b, "line").filter(|&l| l != entry.line);
                            entry.message = s(b, "message");
                        }
                    }
                }
            }
            "process" => {
                self.debuggee_pid = body
                    .get("systemProcessId")
                    .and_then(Value::as_u64)
                    .and_then(|p| u32::try_from(p).ok());
            }
            "exited" => {
                self.exit_code = body.get("exitCode").and_then(Value::as_i64);
                if let Some(code) = self.exit_code {
                    self.push_console("console", format!("The program exited with code {code}."));
                }
            }
            "terminated" => {
                if !self.state.is_live() {
                    return;
                }
                self.stop_requested = true;
                self.state = SessionState::Terminating;
                self.disconnect();
            }
            _ => {}
        }
        let _ = events;
    }

    fn push_console(&mut self, category: &str, text: String) {
        if self.console.len() >= self.limits.console_lines {
            self.console.pop_front();
            self.console_dropped += 1;
        }
        self.console.push_back(ConsoleLine {
            category: category.to_owned(),
            text: truncate(text, self.limits.console_line_bytes),
        });
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.connection.kill();
    }
}
