//! Task contracts: what a provider returns for build, check, restore, run
//! and test, and how it turns the tool's output into structured results.
//!
//! The provider only *describes* a command ([`Invocation`]) and supplies an
//! [`OutputParser`]. The host validates trust, scope, the executable and the
//! environment, runs it under the process supervisor, bounds the output and
//! decides which parsed results to keep. A parser reports only what the tool
//! printed; an exit code alone never becomes a diagnostic or a test result.

use std::fmt;
use std::path::PathBuf;

use super::Invocation;

/// What a task does. Hosts use it for grouping and for the default
/// "build"/"test" shortcuts; it does not change how the task runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TaskAction {
    Build,
    Check,
    Restore,
    Run,
    Test,
}

impl TaskAction {
    pub const ALL: [TaskAction; 5] = [
        TaskAction::Build,
        TaskAction::Check,
        TaskAction::Restore,
        TaskAction::Run,
        TaskAction::Test,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TaskAction::Build => "Build",
            TaskAction::Check => "Check",
            TaskAction::Restore => "Restore",
            TaskAction::Run => "Run",
            TaskAction::Test => "Test",
        }
    }
}

/// Which output stream a line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskSeverity {
    Error,
    Warning,
    Note,
}

/// A problem the tool reported. `path` is as printed: relative paths are
/// resolved by the host against the task's working directory and must stay
/// inside the workspace to be navigable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDiagnostic {
    pub path: PathBuf,
    /// One-based, as tools print them.
    pub line: u32,
    pub column: Option<u32>,
    pub severity: TaskSeverity,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestOutcome {
    Passed,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestResult {
    pub name: String,
    pub outcome: TestOutcome,
    /// Failure message or reason for skipping, as printed.
    pub message: Option<String>,
    /// Where the failure was reported, if the tool printed it.
    pub location: Option<(PathBuf, u32)>,
}

/// Results a parser produced for one line (or at the end).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedItem {
    Diagnostic(TaskDiagnostic),
    Test(TestResult),
    /// The line looked like a result but could not be read; counted and
    /// shown, never guessed.
    Malformed(String),
    /// A file the tool reported building (for example a test or binary
    /// executable), for debugging and running without guessing paths.
    Artifact(BuildArtifact),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildArtifact {
    /// Target name as the tool reports it.
    pub target: String,
    /// e.g. `bin`, `lib`, `test`.
    pub kind: String,
    pub executable: PathBuf,
    /// Built as a test harness.
    pub test: bool,
}

/// Turns a tool's output into structured results. Called with each line
/// (without the line ending, possibly truncated by the host) in the order
/// the host read it; stdout and stderr are interleaved as they arrive.
pub trait OutputParser: Send + fmt::Debug {
    fn line(&mut self, stream: OutputStream, line: &str, out: &mut Vec<ParsedItem>);

    /// The process ended; flush anything pending (for example a multi-line
    /// diagnostic).
    fn finish(&mut self, _out: &mut Vec<ParsedItem>) {}
}

/// For tools whose output has no structure Sorite knows: raw output only.
#[derive(Debug, Default, Clone, Copy)]
pub struct RawOutput;

impl OutputParser for RawOutput {
    fn line(&mut self, _stream: OutputStream, _line: &str, _out: &mut Vec<ParsedItem>) {}
}

/// A resolved task: the command and the parser for its output.
#[derive(Debug)]
pub struct TaskPlan {
    pub invocation: Invocation,
    pub parser: Box<dyn OutputParser>,
}
