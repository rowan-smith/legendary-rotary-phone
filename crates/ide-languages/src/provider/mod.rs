//! Language provider contracts.
//!
//! A *provider* is trusted code compiled into the IDE that answers one kind
//! of language question: where projects are, which toolchain is installed,
//! which language server gives semantics, which tasks a project offers and
//! how to launch a debugger. Extension manifests are data: a language
//! contribution names providers by [`ProviderId`], and the host resolves
//! those names against this registry. A manifest can never name an
//! executable or load code.
//!
//! Every method is synchronous and UI-free. Hosts call them from background
//! workers with a [`CancelToken`], over a bounded [`WorkspaceSnapshot`], and
//! treat [`ProviderError::Unsupported`] as an explicit "not available".

mod bundled;
mod csharp_predict;
mod dotnet;
mod python;
mod python_predict;
mod rust;
mod rust_predict;
mod snapshot;
pub mod task;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::capability::CapabilitySet;
use crate::language::LanguageId;
use crate::lsp::ServerConfig;
use crate::predict::{PredictInput, PredictResult, Value};

pub use bundled::{bundled_providers, find_on_path, find_versioned_on_path};
pub use snapshot::{SnapshotEntry, SnapshotLimits, WorkspaceSnapshot};
pub use task::{
    BuildArtifact, OutputParser, OutputStream, ParsedItem, RawOutput, TaskAction, TaskDiagnostic,
    TaskPlan, TaskSeverity, TestOutcome, TestResult,
};

/// Version of the provider contract implemented by this build. A language
/// contribution declares the version it was written for and is refused if
/// it is newer.
/// Version 2 added task actions and output parsers ([`TaskPlan`]);
/// version 3 added prediction ([`LanguageProvider::predict`]).
pub const PROVIDER_CONTRACT_VERSION: u32 = 3;

/// Stable, qualified provider name: `publisher.extension/local-name`, e.g.
/// `axiom.rust/project`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProviderId(Arc<str>);

impl ProviderId {
    /// Parse and validate a qualified provider id.
    pub fn parse(text: &str) -> Result<Self, ProviderError> {
        let valid_part = |part: &str| {
            !part.is_empty()
                && part.split(['-', '_']).all(|p| {
                    !p.is_empty()
                        && p.chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                })
        };
        let ok = text.len() <= 128
            && text.split_once('/').is_some_and(|(owner, local)| {
                owner.contains('.') && owner.split('.').all(valid_part) && valid_part(local)
            });
        if ok {
            Ok(Self(Arc::from(text)))
        } else {
            Err(ProviderError::Invalid(format!(
                "provider id `{text}` must be `publisher.extension/name` in lowercase"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The `publisher.extension` part.
    pub fn owner(&self) -> &str {
        self.0.split_once('/').map_or(&self.0, |(owner, _)| owner)
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The questions a provider can answer. A language contribution names one
/// provider per role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProviderRole {
    Project,
    Toolchain,
    Semantic,
    Tasks,
    Debug,
    /// Predictive debugging from a paused frame.
    Prediction,
    /// AI context and tools (tasks 008 and 019). No methods yet.
    AiContext,
}

impl ProviderRole {
    pub const ALL: [ProviderRole; 7] = [
        ProviderRole::Project,
        ProviderRole::Toolchain,
        ProviderRole::Semantic,
        ProviderRole::Tasks,
        ProviderRole::Debug,
        ProviderRole::Prediction,
        ProviderRole::AiContext,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ProviderRole::Project => "project",
            ProviderRole::Toolchain => "toolchain",
            ProviderRole::Semantic => "semantic",
            ProviderRole::Tasks => "tasks",
            ProviderRole::Debug => "debug",
            ProviderRole::Prediction => "prediction",
            ProviderRole::AiContext => "ai_context",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    #[error("cancelled")]
    Cancelled,
    /// The provider does not offer this capability. Not a failure.
    #[error("{provider} does not provide {role}")]
    Unsupported {
        provider: ProviderId,
        role: &'static str,
    },
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Failed(String),
}

impl ProviderError {
    pub fn unsupported(provider: &ProviderId, role: ProviderRole) -> Self {
        Self::Unsupported {
            provider: provider.clone(),
            role: role.label(),
        }
    }
}

/// Cooperative cancellation shared between the host and a provider call.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// `Err(Cancelled)` once cancelled, for use with `?`.
    pub fn check(&self) -> Result<(), ProviderError> {
        if self.is_cancelled() {
            Err(ProviderError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// A file name that marks a project root. `Suffix(".csproj")` matches any
/// file ending in that suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootMarker {
    File(&'static str),
    Suffix(&'static str),
}

impl RootMarker {
    pub fn matches(self, file_name: &str) -> bool {
        match self {
            RootMarker::File(name) => file_name == name,
            RootMarker::Suffix(suffix) => {
                file_name.len() > suffix.len() && file_name.ends_with(suffix)
            }
        }
    }
}

/// A project found in a workspace snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDescriptor {
    /// Stable within a workspace: `provider id` + `#` + relative root.
    pub id: String,
    pub provider: ProviderId,
    pub root: PathBuf,
    pub language: LanguageId,
    pub targets: Vec<ProjectTarget>,
    /// The toolchain the user selected for this project (for example a
    /// Python interpreter), set by the host from saved choices; never
    /// set by discovery.
    pub toolchain: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectTarget {
    pub name: String,
    pub kind: TargetKind,
    /// The package that owns the target, when a project has several. For
    /// .NET, the project file relative to the project root.
    pub package: Option<String>,
    /// Target frameworks, as written (for example `net10.0`); empty when
    /// the ecosystem has none or they could not be read statically.
    pub frameworks: Vec<String>,
    /// Names of other targets this one references directly.
    pub references: Vec<String>,
    /// Facts that could not be read without evaluating the build (for
    /// example a conditional property), shown rather than guessed.
    pub unresolved: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum TargetKind {
    /// A package or project file as a whole.
    #[default]
    Package,
    Solution,
    Library,
    Binary,
    Test,
    Example,
}

/// A toolchain the user could select, found without running anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolchainCandidate {
    pub path: PathBuf,
    /// e.g. `.venv (Python 3.13.1)` or `python3 on PATH`.
    pub label: String,
    /// Why it cannot be used (broken environment), if it cannot.
    pub problem: Option<String>,
}

/// What a toolchain query found. Never installs anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolchainStatus {
    Found {
        name: String,
        path: PathBuf,
        /// `None` when finding the version would mean running a program.
        version: Option<String>,
    },
    Missing {
        name: String,
        guidance: String,
    },
}

/// Inputs to toolchain discovery. `path_var` is the `PATH` to search, passed
/// in so callers control the environment and tests are deterministic.
#[derive(Debug, Clone)]
pub struct ToolchainRequest {
    pub project: Option<ProjectDescriptor>,
    pub path_var: Option<std::ffi::OsString>,
}

/// Semantic service configuration offered by a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticConfig {
    pub server: ServerConfig,
    pub capabilities: CapabilitySet,
}

/// A task a project offers, before it is resolved to a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDescriptor {
    /// Stable within the project, e.g. `build` or `test:unit`.
    pub id: String,
    pub label: String,
    pub provider: ProviderId,
    /// [`ProjectDescriptor::id`].
    pub project: String,
    /// A target within the project, when the provider knows targets.
    pub target: Option<String>,
    pub action: TaskAction,
}

/// A typed command: program and arguments are never joined into a shell
/// string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}

/// A debug configuration as the user or a provider describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugConfig {
    pub name: String,
    pub project: Option<String>,
    pub request: DebugRequest,
    /// The project's selected toolchain (for example the interpreter that
    /// runs the program and the adapter).
    pub toolchain: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugRequest {
    Launch { program: PathBuf, args: Vec<String> },
    Attach { process_id: u32 },
}

/// What the debugger host will start: an adapter and its typed launch.
/// Everything adapter-specific is decided here, by the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub adapter: Invocation,
    /// `adapterID` sent in the protocol's `initialize`.
    pub adapter_id: String,
    pub request: DebugRequest,
    /// The adapter's own `launch` (or `attach`) arguments.
    pub arguments: serde_json::Value,
    pub cwd: PathBuf,
    /// Listing the paused frame's locals runs no program code with this
    /// adapter (so the host may list them for prediction without being
    /// asked). `false` when the adapter may call user code to show a
    /// value (for example `__repr__` or a property getter).
    pub locals_without_side_effects: bool,
}

/// Trusted, compiled-in provider code. Methods default to
/// [`ProviderError::Unsupported`]; a provider overrides those for the roles
/// it lists in [`LanguageProvider::roles`].
pub trait LanguageProvider: Send + Sync + fmt::Debug {
    fn id(&self) -> &ProviderId;

    fn roles(&self) -> &[ProviderRole];

    /// Files that mark a project root, for locating a root without a
    /// snapshot (for example a file given on the command line).
    fn root_markers(&self) -> &[RootMarker] {
        &[]
    }

    fn discover_projects(
        &self,
        _snapshot: &WorkspaceSnapshot,
        _cancel: &CancelToken,
    ) -> Result<Vec<ProjectDescriptor>, ProviderError> {
        Err(ProviderError::unsupported(self.id(), ProviderRole::Project))
    }

    fn discover_toolchain(
        &self,
        _request: &ToolchainRequest,
        _cancel: &CancelToken,
    ) -> Result<ToolchainStatus, ProviderError> {
        Err(ProviderError::unsupported(
            self.id(),
            ProviderRole::Toolchain,
        ))
    }

    /// Toolchains the user can select for `project`: conventional
    /// environments and programs on `path_var`. Lists files; runs nothing.
    fn toolchain_candidates(
        &self,
        _project: &ProjectDescriptor,
        _path_var: Option<&std::ffi::OsStr>,
    ) -> Vec<ToolchainCandidate> {
        Vec::new()
    }

    /// Check a toolchain the user picked and return the path to store.
    fn validate_toolchain(
        &self,
        _project: &ProjectDescriptor,
        _path: &Path,
    ) -> Result<PathBuf, ProviderError> {
        Err(ProviderError::unsupported(
            self.id(),
            ProviderRole::Toolchain,
        ))
    }

    fn semantic(&self) -> Result<SemanticConfig, ProviderError> {
        Err(ProviderError::unsupported(
            self.id(),
            ProviderRole::Semantic,
        ))
    }

    /// Answers to the language server's `workspace/configuration`
    /// requests for `project` (for example its selected interpreter).
    fn server_settings(&self, _project: &ProjectDescriptor) -> Option<serde_json::Value> {
        None
    }

    fn tasks(&self, _project: &ProjectDescriptor) -> Result<Vec<TaskDescriptor>, ProviderError> {
        Err(ProviderError::unsupported(self.id(), ProviderRole::Tasks))
    }

    /// The command for `task` and the parser for its output. The host still
    /// validates the command before running it.
    fn resolve_task(
        &self,
        _project: &ProjectDescriptor,
        _task: &TaskDescriptor,
    ) -> Result<TaskPlan, ProviderError> {
        Err(ProviderError::unsupported(self.id(), ProviderRole::Tasks))
    }

    fn debug_plan(&self, _config: &DebugConfig) -> Result<LaunchPlan, ProviderError> {
        Err(ProviderError::unsupported(self.id(), ProviderRole::Debug))
    }

    /// Read a local the debug adapter `adapter_id` reported (its type name
    /// and display text) as an exact primitive value, or say why it cannot
    /// be. Display text alone is never enough: the type must be one whose
    /// text this adapter is known to render exactly.
    fn prediction_value(
        &self,
        _adapter_id: &str,
        _type_name: Option<&str>,
        _value: &str,
    ) -> Result<Value, String> {
        Err("this language has no prediction".into())
    }

    /// Predict what the paused function does next, from its source and
    /// observed locals only. Runs nothing and asks the debugger nothing;
    /// bounded by [`PredictInput::limits`] and `cancel`.
    fn predict(
        &self,
        _input: &PredictInput,
        _cancel: &CancelToken,
    ) -> Result<PredictResult, ProviderError> {
        Err(ProviderError::unsupported(
            self.id(),
            ProviderRole::Prediction,
        ))
    }
}

/// The providers a language uses, by role, after resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LanguageProviders {
    pub by_role: BTreeMap<ProviderRole, ProviderId>,
}

impl LanguageProviders {
    pub fn get(&self, role: ProviderRole) -> Option<&ProviderId> {
        self.by_role.get(&role)
    }
}

/// All provider implementations known to this build.
#[derive(Debug, Clone, Default)]
pub struct ProviderRegistry {
    providers: BTreeMap<ProviderId, Arc<dyn LanguageProvider>>,
}

impl ProviderRegistry {
    /// The providers compiled into the IDE.
    pub fn bundled() -> Self {
        let mut registry = Self::default();
        for provider in bundled_providers() {
            registry.register(provider).expect("bundled ids are unique");
        }
        registry
    }

    /// Add a provider. Host code only (tests register fakes); manifests
    /// cannot call this.
    pub fn register(&mut self, provider: Arc<dyn LanguageProvider>) -> Result<(), ProviderError> {
        let id = provider.id().clone();
        if self.providers.contains_key(&id) {
            return Err(ProviderError::Invalid(format!(
                "provider `{id}` is already registered"
            )));
        }
        self.providers.insert(id, provider);
        Ok(())
    }

    pub fn get(&self, id: &ProviderId) -> Option<&Arc<dyn LanguageProvider>> {
        self.providers.get(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn LanguageProvider>> {
        self.providers.values()
    }

    /// Resolve manifest references (`role` → id text) into provider ids.
    /// Every reference must name a registered provider that offers that
    /// role.
    pub fn resolve(
        &self,
        references: &BTreeMap<ProviderRole, String>,
    ) -> Result<LanguageProviders, ProviderError> {
        let mut resolved = LanguageProviders::default();
        for (role, text) in references {
            let id = ProviderId::parse(text)?;
            let provider = self.get(&id).ok_or_else(|| {
                ProviderError::Invalid(format!("unknown {} provider `{id}`", role.label()))
            })?;
            if !provider.roles().contains(role) {
                return Err(ProviderError::Invalid(format!(
                    "provider `{id}` does not offer {}",
                    role.label()
                )));
            }
            resolved.by_role.insert(*role, id);
        }
        Ok(resolved)
    }
}

/// Find the nearest ancestor of `file` (at most `max_depth` levels) that
/// contains a root marker, or the file's folder. Reads at most
/// `max_entries` names per directory when suffix markers need a listing.
pub fn project_root_for(
    file: &Path,
    markers: &[RootMarker],
    max_depth: usize,
    max_entries: usize,
) -> PathBuf {
    // A bare relative name such as `README.md` has the empty path as its
    // parent, which no folder can be opened at: resolve against the
    // current directory first.
    let file = std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf());
    let parent = file.parent().map(Path::to_path_buf).unwrap_or_default();
    let has_suffix = markers.iter().any(|m| matches!(m, RootMarker::Suffix(_)));
    parent
        .ancestors()
        .take(max_depth)
        .find(|dir| {
            markers.iter().any(|m| match m {
                RootMarker::File(name) => dir.join(name).exists(),
                RootMarker::Suffix(_) => false,
            }) || (has_suffix
                && std::fs::read_dir(dir).is_ok_and(|entries| {
                    entries.take(max_entries).flatten().any(|e| {
                        let name = e.file_name();
                        let name = name.to_string_lossy();
                        markers.iter().any(|m| m.matches(&name))
                    })
                }))
        })
        .map_or(parent.clone(), Path::to_path_buf)
}

/// Run every provider's project discovery, isolating failures: an error or
/// panic in one provider is reported for that provider only.
pub fn discover_all(
    providers: &[Arc<dyn LanguageProvider>],
    snapshot: &WorkspaceSnapshot,
    cancel: &CancelToken,
) -> Result<DiscoveryReport, ProviderError> {
    let mut report = DiscoveryReport {
        truncated: snapshot.truncated,
        ..DiscoveryReport::default()
    };
    for provider in providers {
        cancel.check()?;
        if !provider.roles().contains(&ProviderRole::Project) {
            continue;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            provider.discover_projects(snapshot, cancel)
        }));
        match result {
            Ok(Ok(projects)) => report.projects.extend(projects),
            Ok(Err(ProviderError::Cancelled)) => return Err(ProviderError::Cancelled),
            Ok(Err(err)) => report
                .failures
                .push((provider.id().clone(), err.to_string())),
            Err(_) => report
                .failures
                .push((provider.id().clone(), "provider panicked".into())),
        }
    }
    report.projects.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(report)
}

/// Ask each project's task provider (by the project's language) which
/// tasks it offers. Failures are isolated per provider; `Unsupported` means
/// the provider has none and is not a failure.
pub fn discover_tasks(
    report: &mut DiscoveryReport,
    task_providers: &[(LanguageId, Arc<dyn LanguageProvider>)],
    cancel: &CancelToken,
) -> Result<(), ProviderError> {
    let mut tasks = Vec::new();
    for project in &report.projects {
        cancel.check()?;
        let Some((_, provider)) = task_providers
            .iter()
            .find(|(language, _)| *language == project.language)
        else {
            continue;
        };
        if !provider.roles().contains(&ProviderRole::Tasks) {
            continue;
        }
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| provider.tasks(project)));
        match result {
            Ok(Ok(found)) => tasks.extend(found.into_iter().filter(|t| t.project == project.id)),
            Ok(Err(ProviderError::Unsupported { .. })) => {}
            Ok(Err(ProviderError::Cancelled)) => return Err(ProviderError::Cancelled),
            Ok(Err(err)) => report
                .failures
                .push((provider.id().clone(), err.to_string())),
            Err(_) => report
                .failures
                .push((provider.id().clone(), "provider panicked".into())),
        }
    }
    tasks.sort_by(|a, b| (&a.project, &a.id).cmp(&(&b.project, &b.id)));
    tasks.dedup_by(|a, b| a.project == b.project && a.id == b.id);
    report.tasks = tasks;
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryReport {
    pub projects: Vec<ProjectDescriptor>,
    /// Tasks the projects offer ([`discover_tasks`]).
    pub tasks: Vec<TaskDescriptor>,
    pub failures: Vec<(ProviderId, String)>,
    /// The snapshot hit a limit, so some projects may be missing.
    pub truncated: bool,
}

#[cfg(test)]
mod tests;
