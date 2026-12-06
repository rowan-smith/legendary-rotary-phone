//! The IDE session: one workspace, its open documents, and the services
//! around them. This is the API the desktop UI drives. The UI thread owns
//! the documents; file reads and writes, directory listings, syntax parsing
//! and language-server processes run in the background. Results come back
//! through [`Ide::poll`] (call it when the waker fires) and are applied only
//! if the document, revision, workspace and service they were computed for
//! are still current.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ide_extensions::{
    CommandAction, Contributed, ExtensionRegistry, ExtensionSource, SettingContribution,
};
use ide_languages::lsp::{
    LanguageServiceManager, ManagerEvent, ServerConfig, ServiceKey, ServiceState, path_to_uri,
};
use ide_languages::provider::{
    CancelToken, DiscoveryReport, LanguageProvider, LanguageProviders, PROVIDER_CONTRACT_VERSION,
    ProviderError, ProviderRegistry, ProviderRole, RootMarker, SnapshotLimits,
};
use ide_languages::{
    Capability, CapabilitySet, DefinitionSource, DocumentCapabilities, GrammarId, HighlightClass,
    LanguageDefinition, LanguageId, LanguageRegistry, SyntaxEdit, SyntaxLimits, SyntaxService,
    SyntaxUpdate,
};
use ide_text::{
    AppliedChange, EditCommand, Movement, Revision, SaveMarker, Selection, TextPosition,
    Utf16Position,
};

use crate::background::{Background, BackgroundLimits, Busy, Job, JobId, Outcome};
use crate::fsio::{Fingerprint, Probe};

use crate::commands::{CommandHandler, CommandRegistry, ids};
use crate::config::{ConfigPaths, Settings};
use crate::decorations::{
    Decoration, DecorationProvider, PatternDecorationProvider, diagnostic_decorations,
};
use crate::documents::{
    DiagnosticsFreshness, DiskState, DocumentDiagnostic, DocumentId, ExternalVersion,
    MAX_MAPPED_EDITS, OpenDocument, OpenError, SaveError, Severity, SyntaxState, read_document,
};
use crate::profile::Profile;
use crate::theme::{self, Theme, ThemeVariant};
use crate::trust::{Permission, Resolved, TrustStore};
use crate::workspace::{ExpandJob, NodeId, Workspace, WorkspaceError};

#[path = "transaction.rs"]
pub mod transaction;

#[path = "fileops.rs"]
pub mod fileops;

#[path = "recovery.rs"]
pub mod recovery;

#[path = "search.rs"]
pub mod search;

#[path = "semantics.rs"]
pub mod semantics;

#[path = "tasks.rs"]
pub mod tasks;

#[path = "terminals.rs"]
pub mod terminals;

#[path = "toolchains.rs"]
mod toolchains;

#[path = "debug.rs"]
pub mod debug;
#[path = "prediction.rs"]
pub mod prediction;

use semantics::SemanticState;

/// Extensions compiled into the application. They go through the same
/// manifest validation as user extensions.
pub const BUNDLED_EXTENSIONS: &[&str] = &[
    include_str!("../../../extensions/todo-highlights/extension.toml"),
    include_str!("../../../extensions/solarized-themes/extension.toml"),
    include_str!("../../../extensions/rust-language/extension.toml"),
    include_str!("../../../extensions/csharp-language/extension.toml"),
    include_str!("../../../extensions/python-language/extension.toml"),
];

/// Folders searched upwards from a file for a project root marker.
const ROOT_SEARCH_DEPTH: usize = 8;
/// Names read per folder when a marker is a file-name suffix.
const ROOT_SEARCH_ENTRIES: usize = 512;

/// Project discovery for the open workspace. Discovery is lazy: it starts
/// on the first [`Ide::request_projects`] and reads names only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProjectsState {
    #[default]
    NotRequested,
    Discovering,
    Ready(DiscoveryReport),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Info(String),
    Warning(String),
    Error(String),
}

impl Notice {
    pub fn text(&self) -> &str {
        match self {
            Notice::Info(t) | Notice::Warning(t) | Notice::Error(t) => t,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdeEvent {
    Notice(Notice),
    /// The UI should show this document (after go-to-definition or an
    /// asynchronous open).
    Navigate(DocumentId),
    /// An asynchronous save finished.
    Saved(DocumentId),
    /// An asynchronous save failed; conflicts carry the external version.
    SaveFailed {
        id: DocumentId,
        error: SaveError,
    },
    /// Something visible changed (diagnostics, service state).
    Changed,
    /// A language server proposed edits (rename, code action): show them
    /// for review before applying.
    Review(Box<transaction::EditProposal>),
}

/// Semantic (language-server) status of a document, for the status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticStatus {
    /// The language has no configured server.
    NoServer,
    DisabledByProfile {
        server: String,
    },
    /// Workspace is restricted; servers may execute workspace code.
    RestrictedWorkspace {
        server: String,
    },
    /// File is outside the open workspace.
    OutsideWorkspace,
    Service {
        server: String,
        state: ServiceState,
        capabilities: CapabilitySet,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageStatus {
    pub language: String,
    /// Grammar in use, if the document is being parsed.
    pub grammar: Option<GrammarId>,
    /// The language has a grammar but the document exceeds
    /// [`ide_languages::syntax::MAX_SYNTAX_BYTES`].
    pub syntax_too_large: bool,
    pub semantic: SemanticStatus,
}

#[derive(Debug, thiserror::Error)]
pub enum CloseError {
    #[error("{0} has unsaved changes")]
    Unsaved(String),
}

#[derive(Debug, thiserror::Error)]
pub enum OpenWorkspaceError {
    #[error("save or discard unsaved changes before opening another folder")]
    UnsavedDocuments,
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOutcome {
    Done,
    /// A UI command (dialogs, panels); the caller handles it.
    NotHandledByCore,
}

/// Proof that work needing a permission was allowed at dispatch. Re-check
/// it with [`Ide::is_authorized`] before applying results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authorization {
    pub permission: Permission,
    epoch: u64,
    root: PathBuf,
}

/// Options for constructing an [`Ide`].
pub struct IdeOptions {
    pub config: ConfigPaths,
    /// Profile id overriding settings (e.g. `--profile rust`).
    pub profile: Option<String>,
    /// Replace language servers (tests and benchmarks use the fake server).
    pub server_overrides: Vec<(LanguageId, Option<ServerConfig>)>,
    /// Called from background threads when [`Ide::poll`] has work.
    pub waker: Box<dyn Fn() + Send + Sync>,
    /// Bounds of the background file workers.
    pub background: BackgroundLimits,
    /// Extra trusted provider implementations (tests use fakes). Manifests
    /// can reference them like bundled providers.
    pub providers: Vec<Arc<dyn LanguageProvider>>,
    /// Extra manifests treated as bundled (tests).
    pub extra_extensions: Vec<String>,
    /// Bounds of the workspace listing used for project discovery.
    pub snapshot_limits: SnapshotLimits,
    /// Bounds of the unsaved-changes recovery store.
    pub recovery: recovery::RecoveryLimits,
    /// Bounds of task execution.
    pub tasks: tasks::TaskLimits,
    /// Bounds of debug sessions.
    pub debug: debug::DebugLimits,
    /// Bounds of one debugger prediction.
    pub prediction: ide_languages::predict::PredictLimits,
}

impl std::fmt::Debug for IdeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdeOptions")
            .field("config", &self.config)
            .field("profile", &self.profile)
            .finish()
    }
}

impl IdeOptions {
    pub fn new(config: ConfigPaths) -> Self {
        Self {
            config,
            profile: None,
            server_overrides: Vec::new(),
            providers: Vec::new(),
            extra_extensions: Vec::new(),
            snapshot_limits: SnapshotLimits::default(),
            recovery: recovery::RecoveryLimits::default(),
            tasks: tasks::TaskLimits::default(),
            debug: debug::DebugLimits::default(),
            prediction: ide_languages::predict::PredictLimits::default(),
            waker: Box::new(|| {}),
            background: BackgroundLimits::default(),
        }
    }
}

/// What a background job was started for.
#[derive(Debug)]
enum PendingJob {
    Open {
        epoch: u64,
        /// Place the caret here once open (go to definition).
        reveal: Option<Utf16Position>,
    },
    Reload {
        doc: DocumentId,
        revision: Revision,
        /// Started by the external-change check, not by the user.
        automatic: bool,
    },
    Save {
        doc: DocumentId,
        marker: SaveMarker,
        path: PathBuf,
    },
    Probe {
        doc: DocumentId,
        known: Fingerprint,
    },
    List {
        epoch: u64,
        job: ExpandJob,
    },
    Discover {
        epoch: u64,
        providers: u64,
    },
    FileOp {
        epoch: u64,
        op: fileops::FileOp,
    },
    Recovery {
        key: String,
        /// A write of this document at this revision (`None`: a removal).
        write: Option<(DocumentId, ide_text::Revision)>,
    },
    Search {
        epoch: u64,
        /// Text searches: which one (older ones are dropped).
        generation: Option<u64>,
    },
    /// An agent tool's listing or search, for this call, started under
    /// this permission epoch.
    AgentScan {
        call: u64,
        epoch: u64,
    },
}

impl PendingJob {
    fn document(&self) -> Option<DocumentId> {
        match self {
            PendingJob::Reload { doc, .. }
            | PendingJob::Save { doc, .. }
            | PendingJob::Probe { doc, .. } => Some(*doc),
            PendingJob::Open { .. }
            | PendingJob::List { .. }
            | PendingJob::Discover { .. }
            | PendingJob::FileOp { .. }
            | PendingJob::Recovery { .. }
            | PendingJob::Search { .. }
            | PendingJob::AgentScan { .. } => None,
        }
    }
}

/// Bytes of a newly opened document highlighted before the editor asks.
const INITIAL_SYNTAX_WINDOW: usize = 64 * 1024;

/// Result of [`Ide::open_file_async`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenRequest {
    /// Already open under this exact path.
    Existing(DocumentId),
    /// Reading in the background; [`IdeEvent::Navigate`] follows.
    Started,
}

pub struct Ide {
    paths: ConfigPaths,
    settings: Settings,
    profiles: Vec<Profile>,
    profile: Profile,
    base_languages: LanguageRegistry,
    languages: LanguageRegistry,
    /// Trusted provider implementations; manifests refer to them by id.
    providers: ProviderRegistry,
    server_overrides: Vec<(LanguageId, Option<ServerConfig>)>,
    projects: ProjectsState,
    /// The running discovery, cancelled when its inputs change.
    discovery: Option<(JobId, CancelToken)>,
    /// Bumped when the set of active providers changes.
    providers_generation: u64,
    snapshot_limits: SnapshotLimits,
    settings_contributions: Vec<Contributed<SettingContribution>>,
    extensions: ExtensionRegistry,
    themes: Vec<Theme>,
    theme: Theme,
    decorators: Vec<Box<dyn DecorationProvider>>,
    commands: CommandRegistry,
    trust: TrustStore,
    workspace: Option<Workspace>,
    documents: BTreeMap<DocumentId, OpenDocument>,
    next_document: u64,
    services: LanguageServiceManager,
    reported_failures: HashSet<ServiceKey>,
    /// Outstanding semantic requests, popups and the problems store.
    semantic: SemanticState,
    /// Task configurations, runs and their queue.
    tasks: tasks::TaskState,
    terminals: terminals::TerminalState,
    debug: debug::DebugState,
    prediction: prediction::PredictionState,
    /// Wakes the UI from background threads.
    waker: Arc<dyn Fn() + Send + Sync>,
    syntax: SyntaxService,
    background: Background,
    /// What each background job was for, to apply or drop its result.
    jobs: HashMap<JobId, PendingJob>,
    /// Documents saved again while a save was in flight.
    resave: HashSet<DocumentId>,
    /// Bumped whenever the workspace or any of its permissions changes, so
    /// work authorised earlier can be recognised and dropped.
    permission_epoch: u64,
    /// Bumped only when another folder is opened.
    workspace_epoch: u64,
    next_tag: u64,
    notices: Vec<Notice>,
    /// Saved toolchain choices per (workspace, project).
    selections: toolchains::Selections,
    /// Largest file opened, reloaded or compared, in bytes.
    max_document_bytes: usize,
    /// Applied edit transactions, for multi-file undo.
    journal: transaction::Journal,
    /// Numbering for untitled documents.
    next_untitled: u64,
    recovery: recovery::RecoveryState,
    search: search::SearchStateHolder,
    keymap: crate::keybindings::Keymap,
    /// Agent listings and searches on the scan pool, by tool call.
    agent_scans: AgentScans,
}

/// Agent tool scans: running ones (to cancel) and finished results not
/// yet taken by the tool host.
#[derive(Debug, Default)]
struct AgentScans {
    running: HashMap<u64, (JobId, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
    done: HashMap<u64, Result<ide_ai::tools::ToolOutput, ide_ai::tools::ToolError>>,
}

impl std::fmt::Debug for Ide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ide")
            .field("profile", &self.profile.id)
            .field("workspace", &self.workspace.as_ref().map(Workspace::root))
            .field("documents", &self.documents.len())
            .finish()
    }
}

impl Ide {
    /// Build a session. Configuration problems are reported as notices and
    /// replaced by safe defaults; construction itself does not fail and does
    /// no network or process activity.
    pub fn new(options: IdeOptions) -> Self {
        let paths = options.config;
        let recovery = recovery::RecoveryState::new(paths.recovery(), options.recovery);
        let mut notices = Vec::new();
        let settings = Settings::load(&paths.settings()).unwrap_or_else(|err| {
            notices.push(Notice::Error(format!("{err}; using default settings")));
            Settings::default()
        });
        let (profiles, profile_errors) = Profile::load_all(&paths.profiles());
        notices.extend(
            profile_errors
                .into_iter()
                .map(|e| Notice::Warning(e.to_string())),
        );
        let wanted = options.profile.unwrap_or_else(|| settings.profile.clone());
        let profile = profiles
            .iter()
            .find(|p| p.id == wanted)
            .cloned()
            .unwrap_or_else(|| {
                notices.push(Notice::Warning(format!(
                    "profile `{wanted}` not found; using `generic`"
                )));
                profiles
                    .iter()
                    .find(|p| p.id == "generic")
                    .cloned()
                    .expect("generic profile is built in")
            });
        let trust = TrustStore::load(&paths.trust()).unwrap_or_else(|err| {
            notices.push(Notice::Error(format!(
                "{err}; all workspaces are restricted and sharing is off"
            )));
            TrustStore::unavailable(&paths.trust(), err.to_string())
        });
        if trust.is_migrated() {
            notices.push(Notice::Info(
                "Trust settings use an older format; they will be upgraded on the next change"
                    .into(),
            ));
        }

        let base_languages = LanguageRegistry::with_builtins();
        let mut providers = ProviderRegistry::bundled();
        for provider in options.providers {
            if let Err(err) = providers.register(provider) {
                notices.push(Notice::Warning(err.to_string()));
            }
        }

        let mut disabled = settings.disabled_extensions.clone();
        disabled.extend(profile.extensions.disabled.iter().cloned());
        let mut extensions = ExtensionRegistry::new();
        for manifest in BUNDLED_EXTENSIONS {
            extensions.add(ExtensionSource::Bundled, manifest, &disabled);
        }
        for manifest in &options.extra_extensions {
            extensions.add(ExtensionSource::Bundled, manifest, &disabled);
        }
        if let Err(err) = extensions.discover(&paths.extensions(), &disabled) {
            notices.push(Notice::Warning(format!(
                "could not read extensions from {}: {err}",
                paths.extensions().display()
            )));
        }

        let (selections, selections_error) = toolchains::load(&paths.toolchain_selections());
        if let Some(err) = selections_error {
            notices.push(Notice::Warning(format!(
                "Saved toolchain choices were ignored: {err}"
            )));
        }
        let waker: Arc<dyn Fn() + Send + Sync> = Arc::from(options.waker);
        let manager_waker = Arc::clone(&waker);
        let mut ide = Self {
            selections,
            services: LanguageServiceManager::new(profile.resources.policy(), move || {
                manager_waker()
            }),
            syntax: SyntaxService::new(SyntaxLimits::default(), Arc::clone(&waker)),
            background: Background::new(options.background, Arc::clone(&waker)),
            waker,
            tasks: tasks::TaskState::new(options.tasks),
            terminals: terminals::TerminalState::default(),
            debug: debug::DebugState::new(options.debug),
            prediction: prediction::PredictionState::new(options.prediction),
            jobs: HashMap::new(),
            resave: HashSet::new(),
            paths,
            settings,
            profiles,
            profile,
            languages: base_languages.clone(),
            base_languages,
            providers,
            server_overrides: options.server_overrides,
            projects: ProjectsState::NotRequested,
            discovery: None,
            providers_generation: 0,
            snapshot_limits: options.snapshot_limits,
            settings_contributions: Vec::new(),
            extensions,
            themes: Vec::new(),
            theme: theme::builtin_dark(),
            decorators: Vec::new(),
            commands: CommandRegistry::with_builtins(),
            trust,
            workspace: None,
            max_document_bytes: ide_text::MAX_DOCUMENT_BYTES,
            documents: BTreeMap::new(),
            next_document: 0,
            reported_failures: HashSet::new(),
            semantic: SemanticState::default(),
            permission_epoch: 0,
            workspace_epoch: 0,
            next_tag: 0,
            notices,
            journal: transaction::Journal::default(),
            next_untitled: 0,
            recovery,
            search: search::SearchStateHolder::default(),
            keymap: crate::keybindings::Keymap::default(),
            agent_scans: AgentScans::default(),
        };
        ide.rebuild_contributions();
        ide
    }

    // ---- accessors ----------------------------------------------------------

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn config_paths(&self) -> &ConfigPaths {
        &self.paths
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn themes(&self) -> &[Theme] {
        &self.themes
    }

    pub fn commands(&self) -> &CommandRegistry {
        &self.commands
    }

    pub fn extensions(&self) -> &ExtensionRegistry {
        &self.extensions
    }

    pub fn languages(&self) -> &LanguageRegistry {
        &self.languages
    }

    /// Bumped on every trust, permission or workspace change.
    pub fn permission_epoch(&self) -> u64 {
        self.permission_epoch
    }

    /// Whether AI is configured and switched on.
    pub fn ai_enabled(&self) -> bool {
        self.settings.ai.as_ref().is_some_and(|a| a.enabled)
    }

    /// Turn AI on or off globally and remember the choice.
    pub fn set_ai_enabled(&mut self, enabled: bool) {
        if let Some(ai) = &mut self.settings.ai
            && ai.enabled != enabled
        {
            ai.enabled = enabled;
            self.persist_settings();
        }
    }

    pub fn providers(&self) -> &ProviderRegistry {
        &self.providers
    }

    /// Project discovery state for the open workspace.
    pub fn projects(&self) -> &ProjectsState {
        &self.projects
    }

    /// Start project discovery if it has not run for the current workspace
    /// and providers. Reads file names (and small manifests) on a
    /// background worker; never runs project code or starts a service.
    pub fn request_projects(&mut self) -> Result<(), Busy> {
        if !matches!(
            self.projects,
            ProjectsState::NotRequested | ProjectsState::Failed(_)
        ) {
            return Ok(());
        }
        let Some(workspace) = &self.workspace else {
            return Ok(());
        };
        let cancel = CancelToken::new();
        let job = Job::Discover {
            root: workspace.root().to_path_buf(),
            limits: self.snapshot_limits.clone(),
            providers: self.active_providers(ProviderRole::Project),
            task_providers: self.task_providers(),
            cancel: cancel.clone(),
        };
        let id = self.background.submit(job)?;
        self.jobs.insert(
            id,
            PendingJob::Discover {
                epoch: self.workspace_epoch,
                providers: self.providers_generation,
            },
        );
        self.discovery = Some((id, cancel));
        self.projects = ProjectsState::Discovering;
        Ok(())
    }

    /// The folder to open for `file`: the nearest ancestor with a project
    /// marker from an active provider (or a generic marker such as `.git`),
    /// else the file's folder. Checks at most a few folders.
    pub fn project_root_for(&self, file: &Path) -> PathBuf {
        let mut markers: Vec<RootMarker> = self
            .providers
            .iter()
            .filter(|p| p.roles().is_empty())
            .flat_map(|p| p.root_markers().iter().copied())
            .collect();
        for provider in self.active_providers(ProviderRole::Project) {
            markers.extend(provider.root_markers().iter().copied());
        }
        ide_languages::provider::project_root_for(
            file,
            &markers,
            ROOT_SEARCH_DEPTH,
            ROOT_SEARCH_ENTRIES,
        )
    }

    /// Providers that active languages use for `role`, without duplicates.
    pub fn active_providers(&self, role: ProviderRole) -> Vec<Arc<dyn LanguageProvider>> {
        let mut seen = BTreeSet::new();
        self.languages
            .iter()
            .filter_map(|l| l.providers.get(role))
            .filter(|id| seen.insert((*id).clone()))
            .filter_map(|id| self.providers.get(id).cloned())
            .collect()
    }

    /// The task provider of each active language.
    pub(crate) fn task_providers(&self) -> Vec<(LanguageId, Arc<dyn LanguageProvider>)> {
        self.languages
            .iter()
            .filter_map(|l| {
                let id = l.providers.get(ProviderRole::Tasks)?;
                Some((l.id.clone(), self.providers.get(id)?.clone()))
            })
            .collect()
    }

    fn cancel_discovery(&mut self) {
        if let Some((job, cancel)) = self.discovery.take() {
            cancel.cancel();
            self.background.cancel(job);
            self.jobs.remove(&job);
        }
        self.projects = ProjectsState::NotRequested;
    }

    pub fn workspace(&self) -> Option<&Workspace> {
        self.workspace.as_ref()
    }

    /// Mutable access for expanding the file tree.
    pub fn workspace_mut(&mut self) -> Option<&mut Workspace> {
        self.workspace.as_mut()
    }

    pub fn document(&self, id: DocumentId) -> Option<&OpenDocument> {
        self.documents.get(&id)
    }

    pub fn documents(&self) -> impl Iterator<Item = &OpenDocument> {
        self.documents.values()
    }

    pub fn has_unsaved_documents(&self) -> bool {
        self.documents.values().any(OpenDocument::is_dirty)
    }

    pub fn service_statuses(&self) -> Vec<ide_languages::lsp::ServiceStatus> {
        self.services.statuses()
    }

    pub fn service_pids(&self) -> Vec<u32> {
        self.services.pids()
    }

    /// The folder the document's language server is rooted at, once the
    /// document is attached to one.
    pub fn service_root_of(&self, id: DocumentId) -> Option<&Path> {
        self.documents
            .get(&id)?
            .service
            .as_ref()
            .map(|k| k.root.as_path())
    }

    pub fn services_spawned(&self) -> u64 {
        self.services.spawn_count()
    }

    /// Notices produced outside `poll` (startup, command errors).
    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    // ---- workspace ------------------------------------------------------------

    /// Open a folder. Closes all (clean) documents of the previous workspace;
    /// refuses if any document has unsaved changes.
    pub fn open_workspace(&mut self, path: &Path) -> Result<(), OpenWorkspaceError> {
        if self.has_unsaved_documents() {
            return Err(OpenWorkspaceError::UnsavedDocuments);
        }
        // Decisions another running instance saved since this one started.
        self.trust.refresh();
        let trust = &self.trust;
        let workspace = Workspace::open(
            path,
            |root| trust.state(root),
            &self.profile.workspace.excluded_dirs,
        )?;
        let ids: Vec<_> = self.documents.keys().copied().collect();
        for id in ids {
            let _ = self.close_document(id, true);
        }
        // Non-blocking: old services finish stopping in the background.
        self.services.stop_all();
        self.reported_failures.clear();
        self.reset_semantics();
        // Listings and opens for the old folder no longer apply.
        self.cancel_jobs(|job| matches!(job, PendingJob::Open { .. } | PendingJob::List { .. }));
        self.cancel_discovery();
        self.reset_tasks();
        self.close_all_terminals();
        self.debug_kill("another folder was opened");
        self.permission_epoch += 1;
        self.workspace_epoch += 1;
        log::info!(
            "opened workspace {} ({:?})",
            workspace.root().display(),
            workspace.trust()
        );
        self.workspace = Some(workspace);
        self.cancel_search();
        self.cancel_agent_scans();
        self.invalidate_file_list();
        self.scan_recovery();
        Ok(())
    }

    /// How `permission` resolves for the open workspace (explicit,
    /// inherited or default), for display.
    pub fn workspace_permission(&self, permission: Permission) -> Option<Resolved> {
        let workspace = self.workspace.as_ref()?;
        Some(self.trust.resolve(workspace.root(), permission))
    }

    /// Why trust settings are unusable, if they are.
    pub fn trust_unavailable_reason(&self) -> Option<&str> {
        self.trust.unavailable_reason()
    }

    /// Authorise work that needs `permission` in the open workspace. Check
    /// the returned token again with [`Ide::is_authorized`] before applying
    /// results; a trust change or workspace switch invalidates it.
    pub fn authorize(&self, permission: Permission) -> Result<Authorization, String> {
        let workspace = self.workspace.as_ref().ok_or("no workspace is open")?;
        let resolved = self.trust.resolve(workspace.root(), permission);
        if !resolved.is_granted() {
            return Err(match permission {
                Permission::WorkspaceExecution => {
                    "this folder is restricted; trust it to run its tools".into()
                }
                Permission::ExternalSharing => {
                    "sharing this folder with external services is turned off".into()
                }
            });
        }
        Ok(Authorization {
            permission,
            epoch: self.permission_epoch,
            root: workspace.root().to_path_buf(),
        })
    }

    /// Authorise `permission` for work whose actual scope is `scope` (a
    /// service root, task working folder, program or debug folder inside
    /// the open workspace). Besides the workspace root, the nearest
    /// decision for `scope` must allow it and no folder below `scope` may
    /// be explicitly denied (see [`crate::trust::ScopeCheck`]).
    pub fn authorize_scope(
        &self,
        permission: Permission,
        scope: &Path,
    ) -> Result<Authorization, String> {
        let authorization = self.authorize(permission)?;
        self.trust
            .scope_check(&authorization.root, permission)
            .allows_scope(scope)?;
        Ok(authorization)
    }

    /// Decisions for `permission` around the open workspace, for checks
    /// off the UI thread and per path.
    pub(crate) fn scope_check(&self, permission: Permission) -> Option<crate::trust::ScopeCheck> {
        let workspace = self.workspace.as_ref()?;
        Some(self.trust.scope_check(workspace.root(), permission))
    }

    /// Whether an earlier authorisation still holds.
    pub fn is_authorized(&self, authorization: &Authorization) -> bool {
        authorization.epoch == self.permission_epoch
            && self.workspace.as_ref().is_some_and(|w| {
                w.root() == authorization.root
                    && self
                        .trust
                        .resolve(w.root(), authorization.permission)
                        .is_granted()
            })
    }

    /// Grant or revoke trust (workspace execution) for the open folder.
    ///
    /// A grant is saved before it takes effect. A revocation takes effect
    /// immediately, cancelling dependent work, even if saving it fails; the
    /// error then says it will not survive a restart.
    pub fn set_workspace_trust(&mut self, trusted: bool) -> Result<(), String> {
        self.set_workspace_permission(Permission::WorkspaceExecution, trusted)
    }

    /// Allow or deny sending this folder's content to external services.
    pub fn set_workspace_sharing(&mut self, allowed: bool) -> Result<(), String> {
        self.set_workspace_permission(Permission::ExternalSharing, allowed)
    }

    fn set_workspace_permission(
        &mut self,
        permission: Permission,
        granted: bool,
    ) -> Result<(), String> {
        let Some(workspace) = &self.workspace else {
            return Err("no workspace is open".into());
        };
        let root = workspace.root().to_path_buf();
        let result = if granted {
            self.trust.grant(&root, permission)
        } else {
            self.trust.deny(&root, permission)
        };
        // Any change (even a failed revoke, which still applies) invalidates
        // earlier authorisations.
        self.permission_epoch += 1;
        // Scans started under the old decision stop now rather than at
        // their deadline; their results would be refused anyway.
        self.cancel_agent_scans();
        let persisted = result.map_err(|err| {
            if granted {
                format!("{err}; {} was not granted", permission.label())
            } else {
                format!(
                    "{err}; {} is off for now but will be back after a restart unless the trust file is fixed",
                    permission.label()
                )
            }
        });
        if permission == Permission::WorkspaceExecution {
            self.apply_execution_trust();
        }
        persisted
    }

    /// Bring running services in line with the current execution trust.
    fn apply_execution_trust(&mut self) {
        let Some(workspace) = &mut self.workspace else {
            return;
        };
        let state = self.trust.state(workspace.root());
        workspace.set_trust(state);
        let ids: Vec<_> = self.documents.keys().copied().collect();
        if state.is_trusted() {
            self.reported_failures.clear();
            for id in ids {
                self.attach_service(id);
            }
        } else {
            self.reset_semantics();
            self.cancel_all_tasks("trust was revoked");
            self.close_all_terminals();
            self.debug_kill("trust was revoked");
            let mut keys = BTreeSet::new();
            for id in ids {
                if let Some(doc) = self.documents.get_mut(&id)
                    && let Some(key) = doc.service.take()
                {
                    doc.diagnostics.clear();
                    keys.insert(key);
                }
            }
            for key in keys {
                self.services.stop(&key);
            }
        }
    }

    // ---- documents ------------------------------------------------------------

    /// Open a file, or return the existing document for it. Reads on the
    /// calling thread; the UI uses [`Ide::open_file_async`].
    pub fn open_file(&mut self, path: &Path) -> Result<DocumentId, OpenError> {
        let canonical = crate::workspace::canonicalize(path).map_err(|err| OpenError::Io {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        if let Some(doc) = self.documents.values().find(|d| d.path == canonical) {
            return Ok(doc.id);
        }
        let (text, fingerprint) = read_document(&canonical, self.max_document_bytes)?;
        Ok(self.insert_document(canonical, text, Some(fingerprint)))
    }

    /// Open a file without blocking: canonicalising, reading and decoding
    /// happen on a background thread, and [`IdeEvent::Navigate`] (or an
    /// error notice) arrives through [`Ide::poll`].
    pub fn open_file_async(&mut self, path: &Path) -> Result<OpenRequest, Busy> {
        if let Some(doc) = self.documents.values().find(|d| d.path == path) {
            return Ok(OpenRequest::Existing(doc.id));
        }
        self.start_open(path, None)?;
        Ok(OpenRequest::Started)
    }

    fn start_open(&mut self, path: &Path, reveal: Option<Utf16Position>) -> Result<(), Busy> {
        let id = self.background.submit(Job::Open {
            path: path.to_path_buf(),
            limit: self.max_document_bytes,
        })?;
        self.jobs.insert(
            id,
            PendingJob::Open {
                epoch: self.workspace_epoch,
                reveal,
            },
        );
        Ok(())
    }

    /// Register a loaded document (the owner commit), then start syntax and
    /// language-service work for it.
    fn insert_document(
        &mut self,
        canonical: PathBuf,
        text: ide_text::Document,
        fingerprint: Option<Fingerprint>,
    ) -> DocumentId {
        let language = self.languages.detect(&canonical);
        self.next_document += 1;
        let id = DocumentId(self.next_document);
        let document = OpenDocument {
            id,
            uri: path_to_uri(&canonical),
            path: canonical,
            language: language.id.clone(),
            text,
            selection: Selection::default(),
            preferred_column: None,
            syntax: None,
            diagnostics: Vec::new(),
            diagnostics_freshness: DiagnosticsFreshness::None,
            lsp_base: 0,
            service: None,
            fingerprint,
            disk_state: DiskState::InSync,
            external: None,
            acknowledged: None,
            untitled: false,
        };
        if document.text.had_mixed_line_endings() {
            self.notices.push(Notice::Warning(format!(
                "{} has mixed line endings; saving will normalise them to {}",
                document.file_name(),
                document.text.line_ending().label()
            )));
        }
        let grammar = language.grammar;
        self.documents.insert(id, document);
        self.start_syntax(id, grammar);
        self.attach_service(id);
        id
    }

    /// Register an empty buffer for a file that does not exist yet. Saving
    /// creates it and refuses to overwrite a file created meanwhile.
    fn insert_new_file(&mut self, path: PathBuf) -> DocumentId {
        self.insert_document(path, ide_text::Document::new(), None)
    }

    /// A new, empty, untitled document. It must be saved with
    /// [`save_as`](Self::save_as).
    pub fn new_untitled(&mut self) -> DocumentId {
        self.next_untitled += 1;
        let name = PathBuf::from(format!("Untitled-{}", self.next_untitled));
        let id = self.insert_new_file(name);
        if let Some(doc) = self.documents.get_mut(&id) {
            doc.untitled = true;
        }
        id
    }

    /// Hand a document to the syntax worker (or stop if it has no grammar).
    fn start_syntax(&mut self, id: DocumentId, grammar: Option<GrammarId>) {
        self.syntax.close(id.0);
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        doc.syntax = None;
        let Some(grammar) = grammar.filter(|_| self.syntax.is_available()) else {
            return;
        };
        let revision = doc.revision().0;
        doc.syntax = Some(SyntaxState::new(grammar, revision));
        // Start with the top of the file; the editor asks for what it shows.
        let window = 0..doc.text.len_bytes().min(INITIAL_SYNTAX_WINDOW);
        self.syntax
            .open(id.0, grammar, revision, doc.text.rope().clone(), window);
    }

    /// Close a document. Refuses to discard unsaved changes unless `force`.
    pub fn close_document(&mut self, id: DocumentId, force: bool) -> Result<(), CloseError> {
        let Some(doc) = self.documents.get(&id) else {
            return Ok(());
        };
        if doc.is_dirty() && !force {
            return Err(CloseError::Unsaved(doc.file_name()));
        }
        self.recovery_remove(id);
        let doc = self.documents.remove(&id).expect("checked above");
        self.journal.forget(id);
        if let (Some(key), Some(uri)) = (&doc.service, &doc.uri) {
            self.services.close_document(key, uri);
        }
        self.syntax.close(id.0);
        self.resave.remove(&id);
        self.semantics_document_changed(id, true);
        self.cancel_jobs(|job| job.document() == Some(id));
        Ok(())
    }

    /// Apply an editing command at the document's selection.
    pub fn edit(&mut self, id: DocumentId, command: EditCommand) {
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        let mut selection = doc.selection;
        let options = self.settings.editor.edit_options();
        let typed = match &command {
            EditCommand::Type(text) => Some(text.clone()),
            _ => None,
        };
        let deleted = matches!(
            command,
            EditCommand::Backspace | EditCommand::DeleteForward | EditCommand::DeleteWordBackward
        );
        let typing = typed.is_some() || deleted;
        match doc.text.execute_with(&mut selection, command, options) {
            Ok(changes) => {
                doc.selection = selection;
                doc.preferred_column = None;
                self.after_changes(id, &changes);
                if typing {
                    self.semantics_typed(id, typed.as_deref(), deleted);
                } else {
                    self.semantics_caret_moved(id);
                }
            }
            Err(err) => self
                .notices
                .push(Notice::Error(format!("edit rejected: {err}"))),
        }
    }

    pub fn move_caret(&mut self, id: DocumentId, movement: Movement, extend: bool) {
        self.caret_moved(id);
        if let Some(doc) = self.documents.get_mut(&id) {
            let mut preferred = doc.preferred_column;
            doc.selection =
                doc.text
                    .move_selection(doc.selection, movement, extend, &mut preferred);
            doc.preferred_column = preferred;
            doc.text.break_undo_group();
        }
    }

    pub fn set_selection(&mut self, id: DocumentId, selection: Selection) {
        self.caret_moved(id);
        if let Some(doc) = self.documents.get_mut(&id) {
            doc.selection = selection.clamped(doc.text.len_chars());
            doc.preferred_column = None;
            doc.text.break_undo_group();
        }
    }

    pub fn select_all(&mut self, id: DocumentId) {
        self.caret_moved(id);
        if let Some(doc) = self.documents.get_mut(&id) {
            doc.selection = Selection::new(0, doc.text.len_chars());
        }
    }

    pub fn selected_text(&self, id: DocumentId) -> Option<String> {
        let doc = self.documents.get(&id)?;
        (!doc.selection.is_empty()).then(|| doc.text.slice_to_string(doc.selection.range()))
    }

    pub fn undo(&mut self, id: DocumentId) {
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        if let Some((changes, selection)) = doc.text.undo() {
            doc.selection = selection;
            self.after_changes(id, &changes);
        }
    }

    pub fn redo(&mut self, id: DocumentId) {
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        if let Some((changes, selection)) = doc.text.redo() {
            doc.selection = selection;
            self.after_changes(id, &changes);
        }
    }

    fn after_changes(&mut self, id: DocumentId, changes: &[AppliedChange]) {
        if changes.is_empty() {
            return;
        }
        // Any edit makes outstanding answers about this document stale.
        self.semantics_document_changed(id, false);
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        let revision = doc.revision().0;
        if let Some(syntax) = &mut doc.syntax {
            // Never parses here: the worker gets a snapshot and the edits.
            let edits: Vec<SyntaxEdit> = changes.iter().map(SyntaxEdit::from).collect();
            if syntax.since.len() + edits.len() > MAX_MAPPED_EDITS {
                syntax.since.clear();
                syntax.since_overflow = true;
            } else if !syntax.since_overflow {
                syntax.since.extend(edits.iter().map(|e| (revision, *e)));
            }
            self.syntax.update(
                id.0,
                syntax.posted,
                revision,
                edits,
                doc.text.rope().clone(),
            );
            syntax.posted = revision;
        }
        match doc.diagnostics_freshness {
            // Unknown base text: clearing is the only safe mapping.
            DiagnosticsFreshness::Unversioned => {
                doc.diagnostics.clear();
                doc.diagnostics_freshness = DiagnosticsFreshness::None;
            }
            DiagnosticsFreshness::Versioned { version, .. } => {
                for change in changes {
                    doc.shift_diagnostics(change);
                }
                doc.diagnostics_freshness = DiagnosticsFreshness::Versioned {
                    version,
                    mapped: true,
                };
            }
            DiagnosticsFreshness::None => {}
        }
        if doc.service.is_some() && doc.checked_lsp_version().is_none() {
            // The LSP version would overflow `i32`: reopen at version 0.
            self.reopen_on_server(id);
            return;
        }
        if let (Some(key), Some(uri)) = (&doc.service, &doc.uri) {
            let version = doc.lsp_version();
            let text = &doc.text;
            if let Err(err) = self
                .services
                .change_document(key, uri, version, changes, || text.text())
            {
                log::warn!("could not send change to language server: {err}");
            }
        }
    }

    /// Close and reopen a document on its language server, restarting the
    /// LSP version at 0 for the current text.
    fn reopen_on_server(&mut self, id: DocumentId) {
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        if let (Some(key), Some(uri)) = (doc.service.take(), &doc.uri) {
            self.services.close_document(&key, uri);
        }
        doc.lsp_base = i64::try_from(doc.revision().0).unwrap_or(i64::MAX);
        doc.diagnostics.clear();
        doc.diagnostics_freshness = DiagnosticsFreshness::None;
        self.attach_service(id);
    }

    /// Test hook: pretend the document has been edited so often that its
    /// next LSP version would not fit an `i32`.
    #[doc(hidden)]
    pub fn exhaust_lsp_versions_for_test(&mut self, id: DocumentId) {
        if let Some(doc) = self.documents.get_mut(&id) {
            let revision = i64::try_from(doc.revision().0).unwrap_or(i64::MAX);
            doc.lsp_base = revision - i64::from(i32::MAX);
        }
    }

    fn caret_moved(&mut self, id: DocumentId) {
        self.semantics_caret_moved(id);
    }

    fn cancel_jobs(&mut self, matches: impl Fn(&PendingJob) -> bool) {
        let ids: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|(_, job)| matches(job))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.background.cancel(id);
            self.jobs.remove(&id);
        }
    }

    /// Limit the size of files opened, reloaded or compared. Clamped to
    /// [`ide_text::MAX_DOCUMENT_BYTES`].
    pub fn set_max_document_bytes(&mut self, limit: usize) {
        self.max_document_bytes = limit.min(ide_text::MAX_DOCUMENT_BYTES);
    }

    /// Save a document. Refuses to overwrite a file whose content changed on
    /// disk unless the user acknowledged that exact version (see
    /// [`Ide::overwrite`] and [`Ide::keep_buffer_over_disk`]).
    pub fn save(&mut self, id: DocumentId) -> Result<(), SaveError> {
        let Some(doc) = self.documents.get(&id) else {
            return Ok(());
        };
        if self.is_saving(id) {
            return Err(SaveError::InProgress {
                path: doc.path.clone(),
            });
        }
        if doc.untitled {
            return Err(SaveError::Unsafe {
                path: doc.path.clone(),
                reason: "it has no location yet; use Save As".into(),
            });
        }
        let mut allowed = vec![
            doc.fingerprint
                .map_or(ExternalVersion::Missing, ExternalVersion::Present),
            // Recreating a deleted file cannot lose anyone's data.
            ExternalVersion::Missing,
        ];
        allowed.extend(doc.acknowledged);
        let path = doc.path.clone();
        let bytes = doc.text.to_bytes();
        let revision = doc.revision();
        let result = crate::fsio::save_checked(
            &path,
            &bytes,
            &allowed,
            self.max_document_bytes.max(bytes.len()),
        );
        let doc = self.documents.get_mut(&id).expect("checked above");
        match result {
            Ok(fingerprint) => {
                doc.fingerprint = Some(fingerprint);
                doc.disk_state = DiskState::InSync;
                doc.external = None;
                doc.acknowledged = None;
                if doc.revision() == revision {
                    doc.text.mark_saved();
                }
                if let (Some(key), Some(uri)) = (&doc.service, &doc.uri) {
                    self.services.save_document(key, uri);
                }
                Ok(())
            }
            Err(crate::fsio::WriteError::Conflict(external)) => {
                doc.acknowledged = None;
                doc.external = external;
                doc.disk_state = match external {
                    Some(ExternalVersion::Missing) => DiskState::DeletedOnDisk,
                    _ => DiskState::ModifiedOnDisk,
                };
                Err(SaveError::Conflict { path, external })
            }
            Err(crate::fsio::WriteError::Unsafe(reason)) => {
                doc.disk_state = DiskState::ReplacedOnDisk;
                Err(SaveError::Unsafe { path, reason })
            }
            Err(crate::fsio::WriteError::Io(err)) => Err(SaveError::Io {
                path,
                message: crate::fsio::describe(&err),
            }),
        }
    }

    /// Save on a background thread. The text is captured now (a cheap
    /// snapshot); edits made while the write is in flight keep the document
    /// dirty, and the recorded fingerprint is that of the bytes written.
    /// [`IdeEvent::Saved`] or [`IdeEvent::SaveFailed`] follows. Saving
    /// again while a save is in flight queues one more save.
    pub fn save_async(&mut self, id: DocumentId) -> Result<(), Busy> {
        let in_flight = self
            .jobs
            .values()
            .any(|j| matches!(j, PendingJob::Save { doc, .. } if *doc == id));
        if in_flight {
            self.resave.insert(id);
            return Ok(());
        }
        let Some(doc) = self.documents.get_mut(&id) else {
            return Ok(());
        };
        if doc.untitled {
            self.notices.push(Notice::Warning(format!(
                "{} has no location yet; use Save As",
                doc.file_name()
            )));
            return Ok(());
        }
        let mut allowed = vec![
            doc.fingerprint
                .map_or(ExternalVersion::Missing, ExternalVersion::Present),
            ExternalVersion::Missing,
        ];
        allowed.extend(doc.acknowledged);
        let snapshot = doc.text.snapshot();
        let job = Job::Save {
            path: doc.path.clone(),
            snapshot,
            allowed,
            limit: self.max_document_bytes,
        };
        let path = doc.path.clone();
        let job = self.background.submit(job)?;
        let marker = self
            .documents
            .get_mut(&id)
            .expect("checked above")
            .text
            .begin_save();
        self.jobs.insert(
            job,
            PendingJob::Save {
                doc: id,
                marker,
                path,
            },
        );
        Ok(())
    }

    /// True while a background save of the document is in flight.
    pub fn is_saving(&self, id: DocumentId) -> bool {
        self.jobs
            .values()
            .any(|j| matches!(j, PendingJob::Save { doc, .. } if *doc == id))
    }

    /// Save, replacing exactly the external version the user saw (for
    /// example the one reported by [`SaveError::Conflict`]). If the file
    /// changed again since, this is another conflict.
    pub fn overwrite(
        &mut self,
        id: DocumentId,
        external: ExternalVersion,
    ) -> Result<(), SaveError> {
        if let Some(doc) = self.documents.get_mut(&id) {
            doc.acknowledged = Some(external);
        }
        self.save(id)
    }

    /// Save the buffer to a new file and continue editing it there. The
    /// target must not exist yet; the original file is left untouched.
    pub fn save_as(&mut self, id: DocumentId, target: &Path) -> Result<(), SaveError> {
        let Some(doc) = self.documents.get(&id) else {
            return Ok(());
        };
        if self.is_saving(id) {
            return Err(SaveError::InProgress {
                path: doc.path.clone(),
            });
        }
        let unsafe_err = |reason: String| SaveError::Unsafe {
            path: target.to_path_buf(),
            reason,
        };
        let name = target
            .file_name()
            .ok_or_else(|| unsafe_err("no file name given".into()))?;
        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let parent = crate::workspace::canonicalize(parent).map_err(|err| SaveError::Io {
            path: target.to_path_buf(),
            message: crate::fsio::describe(&err),
        })?;
        let resolved = parent.join(name);
        let bytes = doc.text.to_bytes();
        let revision = doc.revision();
        let fingerprint = crate::fsio::save_checked(
            &resolved,
            &bytes,
            &[ExternalVersion::Missing],
            self.max_document_bytes.max(bytes.len()),
        )
        .map_err(|err| match err {
            crate::fsio::WriteError::Conflict(_) => {
                unsafe_err("a file with that name already exists".into())
            }
            crate::fsio::WriteError::Unsafe(reason) => unsafe_err(reason),
            crate::fsio::WriteError::Io(err) => SaveError::Io {
                path: resolved.clone(),
                message: crate::fsio::describe(&err),
            },
        })?;

        let doc = self.documents.get_mut(&id).expect("checked above");
        doc.untitled = false;
        doc.fingerprint = Some(fingerprint);
        doc.disk_state = DiskState::InSync;
        doc.external = None;
        doc.acknowledged = None;
        if doc.revision() == revision {
            doc.text.mark_saved();
        }
        self.relocate_document(id, resolved);
        Ok(())
    }

    /// Re-register a document under a new path (after Save As or a
    /// rename): language, language service and syntax follow the name.
    fn relocate_document(&mut self, id: DocumentId, path: PathBuf) {
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        if let (Some(key), Some(uri)) = (doc.service.take(), &doc.uri) {
            self.services.close_document(&key, uri);
        }
        let language = self.languages.detect(&path);
        let doc = self.documents.get_mut(&id).expect("checked above");
        let language_changed = doc.language != language.id;
        if language_changed {
            doc.language = language.id.clone();
        }
        doc.uri = path_to_uri(&path);
        doc.path = path;
        doc.diagnostics.clear();
        doc.diagnostics_freshness = DiagnosticsFreshness::None;
        if language_changed {
            self.start_syntax(id, language.grammar);
        }
        self.attach_service(id);
        self.recovery_relocated(id);
    }

    /// Save every dirty document; returns the failures.
    pub fn save_all(&mut self) -> Vec<SaveError> {
        let dirty: Vec<_> = self
            .documents
            .values()
            .filter(|d| d.is_dirty())
            .map(|d| d.id)
            .collect();
        dirty
            .into_iter()
            .filter_map(|id| self.save(id).err())
            .collect()
    }

    /// The current file content, for comparing with the buffer. Uses the
    /// same bounded reader as open and reload.
    pub fn disk_text(&self, id: DocumentId) -> Result<String, OpenError> {
        let Some(doc) = self.documents.get(&id) else {
            return Ok(String::new());
        };
        let (text, _) = read_document(&doc.path, self.max_document_bytes)?;
        Ok(text.text())
    }

    /// Replace the buffer with the file on disk, discarding unsaved edits.
    /// On failure the buffer, history and dirty state are untouched. Reads
    /// on the calling thread; the UI uses [`Ide::reload_async`].
    pub fn reload(&mut self, id: DocumentId) -> Result<(), OpenError> {
        let Some(doc) = self.documents.get(&id) else {
            return Ok(());
        };
        let (fresh, fingerprint) = read_document(&doc.path, self.max_document_bytes)?;
        self.apply_reload(id, fresh, fingerprint);
        Ok(())
    }

    /// Reload from disk on a background thread. The result is applied only
    /// if the buffer has not changed since; otherwise it is dropped and the
    /// user is told.
    pub fn reload_async(&mut self, id: DocumentId) -> Result<(), Busy> {
        self.start_reload(id, false)
    }

    fn start_reload(&mut self, id: DocumentId, automatic: bool) -> Result<(), Busy> {
        let Some(doc) = self.documents.get(&id) else {
            return Ok(());
        };
        if self
            .jobs
            .values()
            .any(|j| matches!(j, PendingJob::Reload { doc, .. } if *doc == id))
        {
            return Ok(());
        }
        let job = self.background.submit(Job::Reload {
            path: doc.path.clone(),
            limit: self.max_document_bytes,
        })?;
        self.jobs.insert(
            job,
            PendingJob::Reload {
                doc: id,
                revision: doc.revision(),
                automatic,
            },
        );
        Ok(())
    }

    fn apply_reload(
        &mut self,
        id: DocumentId,
        fresh: ide_text::Document,
        fingerprint: Fingerprint,
    ) {
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        let change = doc.text.reload_from(fresh);
        doc.fingerprint = Some(fingerprint);
        doc.disk_state = DiskState::InSync;
        doc.external = None;
        doc.acknowledged = None;
        doc.selection = doc.selection.clamped(doc.text.len_chars());
        doc.diagnostics.clear();
        doc.diagnostics_freshness = DiagnosticsFreshness::None;
        self.after_changes(id, &[change]);
    }

    /// Keep the buffer: the external version that was reported becomes the
    /// one the next save may overwrite. If that version could not be read,
    /// the next save reports a fresh conflict instead.
    pub fn keep_buffer_over_disk(&mut self, id: DocumentId) {
        if let Some(doc) = self.documents.get_mut(&id) {
            doc.acknowledged = doc.external.take();
            doc.disk_state = DiskState::InSync;
        }
    }

    /// The differing on-disk version last observed for a document.
    pub fn external_version(&self, id: DocumentId) -> Option<ExternalVersion> {
        self.documents.get(&id).and_then(|d| d.external)
    }

    /// Detect external modifications. Clean documents reload automatically;
    /// dirty ones are flagged and left untouched. Reads on the calling
    /// thread; the UI uses [`Ide::check_external_changes_async`].
    pub fn check_external_changes(&mut self) -> Vec<IdeEvent> {
        let mut events = Vec::new();
        let ids: Vec<_> = self.documents.keys().copied().collect();
        for id in ids {
            let doc = &self.documents[&id];
            let Some(known) = doc.fingerprint else {
                continue;
            };
            let probe = crate::background::probe_file(
                &doc.path,
                &known,
                acknowledged(doc.acknowledged),
                self.max_document_bytes,
            );
            self.apply_probe(id, probe, false, &mut events);
        }
        events
    }

    /// Start external-change checks on background threads. Documents with
    /// a save, reload or check in progress are skipped; results arrive
    /// through [`Ide::poll`].
    pub fn check_external_changes_async(&mut self) {
        let busy: HashSet<DocumentId> = self
            .jobs
            .values()
            .filter_map(PendingJob::document)
            .collect();
        let ids: Vec<_> = self.documents.keys().copied().collect();
        for id in ids {
            let doc = &self.documents[&id];
            let Some(known) = doc.fingerprint else {
                continue;
            };
            if busy.contains(&id) {
                continue;
            }
            let job = Job::Probe {
                path: doc.path.clone(),
                known,
                acknowledged: acknowledged(doc.acknowledged),
                limit: self.max_document_bytes,
            };
            match self.background.submit(job) {
                Ok(job) => {
                    self.jobs.insert(job, PendingJob::Probe { doc: id, known });
                }
                Err(_) => break, // busy: the next focus change checks again
            }
        }
    }

    fn apply_probe(
        &mut self,
        id: DocumentId,
        probe: Probe,
        background: bool,
        events: &mut Vec<IdeEvent>,
    ) {
        let Some(doc) = self.documents.get(&id) else {
            return;
        };
        let name = doc.file_name();
        let dirty = doc.is_dirty();
        let previous = doc.disk_state;
        let doc = self.documents.get_mut(&id).expect("exists");
        let (state, external, message) = match probe {
            Probe::Unchanged => {
                if previous != DiskState::InSync && doc.acknowledged.is_none() {
                    doc.disk_state = DiskState::InSync;
                    doc.external = None;
                }
                return;
            }
            Probe::Refreshed(current) => {
                doc.fingerprint = Some(current);
                return;
            }
            Probe::Modified(Some(_)) if !dirty => {
                if background {
                    // The notice follows when the reload is applied.
                    if let Err(err) = self.start_reload(id, true) {
                        events.push(IdeEvent::Notice(Notice::Warning(format!(
                            "{name} changed on disk: {err}"
                        ))));
                    }
                    return;
                }
                match self.reload(id) {
                    Ok(()) => events.push(IdeEvent::Notice(Notice::Info(format!(
                        "{name} changed on disk and was reloaded"
                    )))),
                    Err(err) => events.push(IdeEvent::Notice(Notice::Error(err.to_string()))),
                }
                return;
            }
            Probe::Modified(current) => (
                DiskState::ModifiedOnDisk,
                current.map(ExternalVersion::Present),
                format!(
                    "{name} changed on disk and has unsaved changes here; choose Reload, Compare or Keep mine"
                ),
            ),
            Probe::Deleted => (
                DiskState::DeletedOnDisk,
                Some(ExternalVersion::Missing),
                format!("{name} was deleted on disk; saving will recreate it"),
            ),
            Probe::Replaced => (
                DiskState::ReplacedOnDisk,
                None,
                format!(
                    "{name} was replaced by a link, folder or special file; saving there is refused, use Save As"
                ),
            ),
            Probe::Inaccessible(reason) => (
                DiskState::Inaccessible,
                None,
                format!("{name} can no longer be read ({reason})"),
            ),
        };
        if previous == state && doc.external == external {
            return; // already reported
        }
        doc.disk_state = state;
        doc.external = external;
        events.push(IdeEvent::Notice(Notice::Warning(message)));
    }

    // ---- language features --------------------------------------------------

    /// Syntax classes for `lines`, as char ranges. Never parses: returns
    /// the worker's latest highlights for this revision, or older ones
    /// shifted through the edits since (spans touching an edit are dropped),
    /// and asks the worker for this window if it is not covered.
    pub fn syntax_spans(
        &self,
        id: DocumentId,
        lines: Range<usize>,
    ) -> Vec<(Range<usize>, HighlightClass)> {
        let Some(doc) = self.documents.get(&id) else {
            return Vec::new();
        };
        let Some(syntax) = &doc.syntax else {
            return Vec::new();
        };
        let text = &doc.text;
        let rope = text.rope();
        let start_byte = rope.line_to_byte(lines.start.min(text.len_lines()));
        let end_byte = rope.line_to_byte(lines.end.min(text.len_lines()));
        let revision = doc.revision().0;
        let covered = syntax.highlights.as_ref().is_some_and(|h| {
            h.revision == revision && h.window.start <= start_byte && h.window.end >= end_byte
        });
        if !covered && syntax.failed.is_none() {
            // Ask for the visible lines plus a screen either side.
            let margin = lines.end.saturating_sub(lines.start).max(1);
            let window_start = rope.line_to_byte(lines.start.saturating_sub(margin));
            let window_end =
                rope.line_to_byte(lines.end.saturating_add(margin).min(text.len_lines()));
            self.syntax.request_window(id.0, window_start..window_end);
        }
        let Some(highlights) = &syntax.highlights else {
            return Vec::new();
        };
        if highlights.revision != revision && syntax.since_overflow {
            return Vec::new(); // cannot be mapped safely: hide until fresh
        }
        let edits: Vec<&SyntaxEdit> = syntax
            .since
            .iter()
            .filter(|(r, _)| *r > highlights.revision)
            .map(|(_, e)| e)
            .collect();
        let map = |byte: usize| edits.iter().try_fold(byte, |b, e| e.map_byte(b));
        highlights
            .spans
            .iter()
            .filter_map(|span| {
                let start = map(span.bytes.start)?;
                let end = map(span.bytes.end)?;
                (start < end && end > start_byte && start < end_byte).then(|| {
                    let start = start.min(text.len_bytes());
                    let end = end.min(text.len_bytes());
                    (text.byte_to_char(start)..text.byte_to_char(end), span.class)
                })
            })
            .collect()
    }

    /// Duration of the worker's latest parse of a document (instrumentation).
    pub fn syntax_parse_time(&self, id: DocumentId) -> Option<Duration> {
        self.documents.get(&id)?.syntax.as_ref()?.parse_time
    }

    /// Decorations for `lines`, ordered by layer.
    pub fn decorations(&self, id: DocumentId, lines: Range<usize>) -> Vec<Decoration> {
        let Some(doc) = self.documents.get(&id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for provider in self
            .decorators
            .iter()
            .filter(|p| p.applies_to(&doc.language))
        {
            provider.decorate(&doc.text, lines.clone(), &mut out);
        }
        diagnostic_decorations(&doc.text, &doc.diagnostics, lines, &mut out);
        out.sort_by_key(|d| d.layer);
        out
    }

    pub fn capabilities(&self, id: DocumentId) -> DocumentCapabilities {
        let mut caps = DocumentCapabilities::default();
        let Some(doc) = self.documents.get(&id) else {
            return caps;
        };
        if doc.syntax.as_ref().is_some_and(|s| s.failed.is_none()) {
            caps.syntax.insert(Capability::SyntaxHighlighting);
        }
        if let SemanticStatus::Service {
            state: ServiceState::Running,
            capabilities,
            ..
        } = self.language_status(id).semantic
        {
            caps.semantic = capabilities;
        }
        caps
    }

    pub fn language_status(&self, id: DocumentId) -> LanguageStatus {
        let Some(doc) = self.documents.get(&id) else {
            return LanguageStatus {
                language: String::new(),
                grammar: None,
                syntax_too_large: false,
                semantic: SemanticStatus::NoServer,
            };
        };
        let definition = self.languages.get(&doc.language);
        let language = definition.map_or_else(|| doc.language.to_string(), |d| d.name.clone());
        let grammar = doc
            .syntax
            .as_ref()
            .filter(|s| s.has_tree)
            .map(|s| s.grammar);
        let syntax_too_large = definition.is_some_and(|d| d.grammar.is_some())
            && doc.text.len_bytes() > ide_languages::syntax::MAX_SYNTAX_BYTES;
        let semantic = match definition.and_then(|d| d.server.as_ref()) {
            None => SemanticStatus::NoServer,
            Some(server) if !self.profile.languages.allows(&server.id) => {
                SemanticStatus::DisabledByProfile {
                    server: server.id.clone(),
                }
            }
            Some(server) => match &self.workspace {
                None => SemanticStatus::OutsideWorkspace,
                Some(ws) if !doc.path.starts_with(ws.root()) => SemanticStatus::OutsideWorkspace,
                Some(ws) if !ws.trust().is_trusted() => SemanticStatus::RestrictedWorkspace {
                    server: server.id.clone(),
                },
                Some(ws) => {
                    let key = doc.service.clone().unwrap_or_else(|| ServiceKey {
                        root: self
                            .service_root(&doc.path, &doc.language)
                            .unwrap_or_else(|| ws.root().to_path_buf()),
                        server_id: server.id.clone(),
                    });
                    match self.services.status(&key) {
                        Some(status) => SemanticStatus::Service {
                            server: server.id.clone(),
                            state: status.state,
                            capabilities: status.capabilities,
                        },
                        None => SemanticStatus::Service {
                            server: server.id.clone(),
                            state: ServiceState::Stopped,
                            capabilities: CapabilitySet::empty(),
                        },
                    }
                }
            },
        };
        LanguageStatus {
            language,
            grammar,
            syntax_too_large,
            semantic,
        }
    }

    /// Restart every language service used by open documents.
    pub fn restart_language_services(&mut self) {
        self.reset_semantics();
        let keys: BTreeSet<_> = self
            .documents
            .values()
            .filter_map(|d| d.service.clone())
            .collect();
        self.reported_failures.clear();
        for key in keys {
            if let Err(err) = self.services.restart(&key) {
                self.notices.push(Notice::Error(err.to_string()));
            }
        }
        self.attach_unattached();
    }

    fn attach_unattached(&mut self) {
        let unattached: Vec<_> = self
            .documents
            .values()
            .filter(|d| d.service.is_none())
            .map(|d| d.id)
            .collect();
        for id in unattached {
            self.attach_service(id);
        }
    }

    /// The folder a language server for `path` is rooted at: the deepest
    /// discovered project of `language` that contains the file, else the
    /// workspace root. One server runs per root, never per file. `None`
    /// while discovery for a language with a project provider has not
    /// finished.
    pub(crate) fn service_root(&self, path: &Path, language: &LanguageId) -> Option<PathBuf> {
        let workspace = self.workspace.as_ref()?;
        let has_projects = self
            .languages
            .get(language)
            .is_some_and(|l| l.providers.get(ProviderRole::Project).is_some());
        match &self.projects {
            ProjectsState::Ready(report) => Some(
                report
                    .projects
                    .iter()
                    .filter(|p| &p.language == language && path.starts_with(&p.root))
                    .map(|p| p.root.clone())
                    .filter(|root| root.starts_with(workspace.root()))
                    .max_by_key(|root| root.components().count())
                    .unwrap_or_else(|| workspace.root().to_path_buf()),
            ),
            ProjectsState::Failed(_) => Some(workspace.root().to_path_buf()),
            _ if !has_projects => Some(workspace.root().to_path_buf()),
            _ => None,
        }
    }

    /// Register a document with its language service if policy allows.
    fn attach_service(&mut self, id: DocumentId) {
        let Some(doc) = self.documents.get(&id) else {
            return;
        };
        if doc.service.is_some() {
            return;
        }
        let Some(workspace) = &self.workspace else {
            return;
        };
        if !doc.path.starts_with(workspace.root())
            || self.authorize(Permission::WorkspaceExecution).is_err()
        {
            return;
        }
        // The document's own folder must not be restricted either.
        if let Some(parent) = doc.path.parent()
            && self
                .scope_check(Permission::WorkspaceExecution)
                .is_none_or(|c| c.allows_path(parent).is_err())
        {
            return;
        }
        let Some(server) = self
            .languages
            .get(&doc.language)
            .and_then(|d| d.server.clone())
        else {
            return;
        };
        if !self.profile.languages.allows(&server.id) {
            return;
        }
        let Some(uri) = doc.uri.clone() else { return };
        let (path, language) = (doc.path.clone(), doc.language.clone());
        let root = match self.service_root(&path, &language) {
            Some(root) => root,
            None => {
                // Project discovery decides the root; attached when it ends.
                let _ = self.request_projects();
                if matches!(self.projects, ProjectsState::Discovering) {
                    return;
                }
                match &self.workspace {
                    Some(workspace) => workspace.root().to_path_buf(),
                    None => return,
                }
            }
        };
        let server = self.server_config_for(&server, &language, &root);
        let key = ServiceKey {
            root,
            server_id: server.id.clone(),
        };
        // The server runs at its root and can reach everything below it.
        if let Err(reason) = self.authorize_scope(Permission::WorkspaceExecution, &key.root) {
            if self.reported_failures.insert(key) {
                self.notices.push(Notice::Warning(format!(
                    "{reason}. Language features are off there; syntax highlighting still works."
                )));
            }
            return;
        }
        let Some(doc) = self.documents.get(&id) else {
            return;
        };
        let version = doc.lsp_version();
        let language_id = doc.language.to_string();
        let text = &doc.text;
        match self
            .services
            .open_document(&key, &server, uri, &language_id, version, || text.text())
        {
            Ok(()) => {
                self.documents.get_mut(&id).expect("exists").service = Some(key);
            }
            Err(err) => {
                if self.reported_failures.insert(key) {
                    self.notices.push(Notice::Warning(format!(
                        "{err}. Syntax highlighting still works; semantic features are unavailable."
                    )));
                }
            }
        }
    }

    /// Process language-service events and timers.
    pub fn poll(&mut self, now: Instant) -> Vec<IdeEvent> {
        let mut events: Vec<IdeEvent> = self
            .take_notices()
            .into_iter()
            .map(IdeEvent::Notice)
            .collect();
        let done = self.background.take();
        self.apply_job_results(done, &mut events);
        self.recovery_tick(now);
        self.semantics_tick(now);
        self.tasks_tick();
        self.debug_tick(now, &mut events);
        if self.apply_syntax_updates() {
            events.push(IdeEvent::Changed);
        }
        for event in self.services.poll(now) {
            match event {
                ManagerEvent::Ready { key } => {
                    for uri in self.services.documents_awaiting_open(&key) {
                        if let Some(doc) = self
                            .documents
                            .values()
                            .find(|d| d.uri.as_ref() == Some(&uri))
                        {
                            let (version, text) = (doc.lsp_version(), doc.text.text());
                            if let Err(err) = self.services.send_open(&key, &uri, version, text) {
                                log::warn!("didOpen failed: {err}");
                            }
                        }
                    }
                    events.push(IdeEvent::Changed);
                }
                ManagerEvent::StateChanged { key, state } => {
                    match &state {
                        ServiceState::Crashed { message } => events.push(IdeEvent::Notice(Notice::Warning(format!(
                            "{} crashed and will restart: {message}",
                            key.server_id
                        )))),
                        ServiceState::Failed { message } => events.push(IdeEvent::Notice(Notice::Error(format!(
                            "{} stopped: {message}. Use \"Restart Language Servers\" to try again.",
                            key.server_id
                        )))),
                        _ => {}
                    }
                    if !matches!(state, ServiceState::Running | ServiceState::Starting) {
                        self.clear_stored_diagnostics(&key.server_id);
                        for doc in self
                            .documents
                            .values_mut()
                            .filter(|d| d.service.as_ref() == Some(&key))
                        {
                            doc.diagnostics.clear();
                            doc.diagnostics_freshness = DiagnosticsFreshness::None;
                        }
                    }
                    events.push(IdeEvent::Changed);
                }
                ManagerEvent::Diagnostics {
                    key,
                    uri,
                    version,
                    diagnostics,
                } => {
                    let open = self
                        .documents
                        .values()
                        .any(|d| d.uri.as_ref() == Some(&uri));
                    let applied = self.apply_diagnostics(&key, &uri, version, diagnostics.clone());
                    // The problems list keeps what every file last got;
                    // stale versions for open documents are not kept.
                    if applied || !open {
                        self.store_diagnostics(&key, &uri, version, &diagnostics);
                        events.push(IdeEvent::Changed);
                    }
                }
                ManagerEvent::Semantic {
                    tag,
                    op,
                    generation,
                    result,
                } => {
                    self.finish_semantic(tag, op, generation, result, &mut events);
                }
                ManagerEvent::Message { key, message } => {
                    events.push(IdeEvent::Notice(Notice::Info(format!(
                        "{}: {message}",
                        key.server_id
                    ))));
                }
            }
        }
        events
    }

    /// Take the syntax worker's latest results. Results for an older
    /// revision are still stored (they are mapped through later edits when
    /// drawn); a newer one is impossible because revisions only grow.
    fn apply_syntax_updates(&mut self) -> bool {
        let mut changed = false;
        for (key, update) in self.syntax.take_updates() {
            let Some(doc) = self.documents.get_mut(&DocumentId(key)) else {
                continue; // closed since
            };
            let Some(syntax) = &mut doc.syntax else {
                continue;
            };
            match update {
                SyntaxUpdate::Highlights {
                    highlights,
                    has_tree,
                    parse_time,
                } => {
                    if syntax
                        .highlights
                        .as_ref()
                        .is_some_and(|h| h.revision > highlights.revision)
                    {
                        continue;
                    }
                    syntax.since.retain(|(r, _)| *r > highlights.revision);
                    if syntax.since.is_empty() {
                        syntax.since_overflow = false;
                    }
                    syntax.highlights = Some(highlights);
                    syntax.has_tree = has_tree;
                    syntax.parse_time = parse_time;
                }
                SyntaxUpdate::Failed(message) => {
                    self.notices.push(Notice::Warning(message.clone()));
                    syntax.failed = Some(message);
                    syntax.highlights = None;
                }
            }
            changed = true;
        }
        changed
    }

    fn apply_job_results(&mut self, done: Vec<(JobId, Outcome)>, events: &mut Vec<IdeEvent>) {
        for (job, outcome) in done {
            let Some(pending) = self.jobs.remove(&job) else {
                continue; // cancelled
            };
            match (pending, outcome) {
                (PendingJob::Recovery { key, write }, Outcome::Skipped) => {
                    self.finish_recovery_job(key, write, Err("cancelled".into()));
                }
                (PendingJob::AgentScan { call, epoch }, outcome) => {
                    // Only the call's own job; a cancelled call is gone.
                    if self
                        .agent_scans
                        .running
                        .get(&call)
                        .is_none_or(|(id, _)| *id != job)
                    {
                        continue;
                    }
                    self.agent_scans.running.remove(&call);
                    let result = match outcome {
                        _ if epoch != self.permission_epoch => Err(ide_ai::tools::ToolError::new(
                            ide_ai::tools::ToolErrorKind::Stale,
                            "the workspace or its permissions changed during the scan",
                        )),
                        Outcome::AgentScanned(result) => result,
                        _ => Err(ide_ai::tools::ToolError::new(
                            ide_ai::tools::ToolErrorKind::Stale,
                            "cancelled",
                        )),
                    };
                    self.agent_scans.done.insert(call, result);
                    events.push(IdeEvent::Changed);
                }
                (_, Outcome::Skipped) => {}
                (PendingJob::Discover { epoch, providers }, Outcome::Discovered(result)) => {
                    if epoch != self.workspace_epoch || providers != self.providers_generation {
                        continue;
                    }
                    self.discovery = None;
                    self.projects = match result {
                        Ok(report) => {
                            for (provider, message) in &report.failures {
                                events.push(IdeEvent::Notice(Notice::Warning(format!(
                                    "project discovery by {provider} failed: {message}"
                                ))));
                            }
                            ProjectsState::Ready(report)
                        }
                        Err(ProviderError::Cancelled) => ProjectsState::NotRequested,
                        Err(err) => ProjectsState::Failed(err.to_string()),
                    };
                    self.apply_toolchain_selections();
                    self.sync_provider_tasks();
                    self.attach_unattached();
                    events.push(IdeEvent::Changed);
                }
                (PendingJob::Open { epoch, reveal }, Outcome::Opened(result)) => {
                    if epoch != self.workspace_epoch {
                        continue;
                    }
                    match result {
                        Ok((canonical, text, fingerprint)) => {
                            // Opened meanwhile (two requests for one file).
                            let id = match self.documents.values().find(|d| d.path == canonical) {
                                Some(doc) => doc.id,
                                None => self.insert_document(canonical, text, Some(fingerprint)),
                            };
                            if let Some(position) = reveal {
                                self.reveal(id, position, events);
                            }
                            events.push(IdeEvent::Navigate(id));
                        }
                        Err(err) => events.push(IdeEvent::Notice(Notice::Error(err.to_string()))),
                    }
                }
                (
                    PendingJob::Reload {
                        doc,
                        revision,
                        automatic,
                    },
                    Outcome::Reloaded(result),
                ) => {
                    let Some(current) = self.documents.get(&doc) else {
                        continue;
                    };
                    let name = current.file_name();
                    if current.revision() != revision {
                        // Edited while reading: never discard those edits.
                        if automatic {
                            if let Some(d) = self.documents.get_mut(&doc) {
                                d.disk_state = DiskState::ModifiedOnDisk;
                            }
                            events.push(IdeEvent::Notice(Notice::Warning(format!(
                                "{name} changed on disk and has unsaved changes here; choose Reload, Compare or Keep mine"
                            ))));
                        } else {
                            events.push(IdeEvent::Notice(Notice::Info(format!(
                                "Reload of {name} was cancelled because it was edited meanwhile"
                            ))));
                        }
                        continue;
                    }
                    match result {
                        Ok((fresh, fingerprint)) => {
                            self.apply_reload(doc, fresh, fingerprint);
                            if automatic {
                                events.push(IdeEvent::Notice(Notice::Info(format!(
                                    "{name} changed on disk and was reloaded"
                                ))));
                            }
                            events.push(IdeEvent::Changed);
                        }
                        Err(err) => events.push(IdeEvent::Notice(Notice::Error(err.to_string()))),
                    }
                }
                (PendingJob::Save { doc, marker, path }, Outcome::Saved(result)) => {
                    self.finish_save(doc, marker, path, result, events);
                }
                (PendingJob::Probe { doc, known }, Outcome::Probed(probe)) => {
                    // A save or reload since the check changed what is known.
                    if self
                        .documents
                        .get(&doc)
                        .is_some_and(|d| d.fingerprint == Some(known))
                        && !self.is_saving(doc)
                    {
                        self.apply_probe(doc, probe, true, events);
                    }
                }
                (PendingJob::List { epoch, job }, Outcome::Listed(listing)) => {
                    if epoch == self.workspace_epoch
                        && let Some(workspace) = &mut self.workspace
                        && workspace.tree.finish_expand(&job, listing)
                    {
                        events.push(IdeEvent::Changed);
                    }
                }
                (PendingJob::FileOp { epoch, op }, Outcome::FileOpDone(result)) => {
                    self.finish_file_op(epoch, op, result, events);
                }
                (PendingJob::Search { epoch, generation }, Outcome::Searched(output)) => {
                    self.finish_search(epoch, generation, output, events);
                }
                (PendingJob::Recovery { key, write }, Outcome::FileOpDone(result)) => {
                    self.finish_recovery_job(key, write, result);
                }

                (pending, _) => log::error!("mismatched background result for {pending:?}"),
            }
        }
    }

    fn finish_save(
        &mut self,
        id: DocumentId,
        marker: SaveMarker,
        path: PathBuf,
        result: Result<Fingerprint, crate::fsio::WriteError>,
        events: &mut Vec<IdeEvent>,
    ) {
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        if doc.path != path {
            return; // saved under another name meanwhile
        }
        match result {
            Ok(fingerprint) => {
                // The fingerprint describes the bytes written, even if the
                // user kept typing; those edits stay dirty.
                doc.fingerprint = Some(fingerprint);
                doc.disk_state = DiskState::InSync;
                doc.external = None;
                doc.acknowledged = None;
                doc.text.finish_save(marker);
                if let (Some(key), Some(uri)) = (&doc.service, &doc.uri) {
                    self.services.save_document(key, uri);
                }
                events.push(IdeEvent::Saved(id));
                if self.resave.remove(&id)
                    && self.documents.get(&id).is_some_and(OpenDocument::is_dirty)
                    && let Err(err) = self.save_async(id)
                {
                    events.push(IdeEvent::Notice(Notice::Error(err.to_string())));
                }
            }
            Err(err) => {
                self.resave.remove(&id);
                let error = match err {
                    crate::fsio::WriteError::Conflict(external) => {
                        doc.acknowledged = None;
                        doc.external = external;
                        doc.disk_state = match external {
                            Some(ExternalVersion::Missing) => DiskState::DeletedOnDisk,
                            _ => DiskState::ModifiedOnDisk,
                        };
                        SaveError::Conflict { path, external }
                    }
                    crate::fsio::WriteError::Unsafe(reason) => {
                        doc.disk_state = DiskState::ReplacedOnDisk;
                        SaveError::Unsafe { path, reason }
                    }
                    crate::fsio::WriteError::Io(err) => SaveError::Io {
                        path,
                        message: crate::fsio::describe(&err),
                    },
                };
                events.push(IdeEvent::SaveFailed { id, error });
            }
        }
    }

    /// Read a directory of the explorer tree in the background.
    pub fn expand_directory(&mut self, node: NodeId) -> Result<(), Busy> {
        let Some(workspace) = &mut self.workspace else {
            return Ok(());
        };
        let Some(job) = workspace.tree.begin_expand(node) else {
            return Ok(());
        };
        match self.background.submit(Job::List(job.clone())) {
            Ok(id) => {
                self.jobs.insert(
                    id,
                    PendingJob::List {
                        epoch: self.workspace_epoch,
                        job,
                    },
                );
                Ok(())
            }
            Err(err) => {
                // Not loading after all; the explorer may ask again.
                workspace.tree.cancel_expand(&job);
                Err(err)
            }
        }
    }

    /// Re-read the explorer tree from the root, in the background.
    pub fn refresh_tree(&mut self) -> Result<(), Busy> {
        let Some(workspace) = &mut self.workspace else {
            return Ok(());
        };
        workspace.tree.reset();
        let root = workspace.tree.root();
        self.cancel_jobs(|job| matches!(job, PendingJob::List { .. }));
        self.expand_directory(root)
    }

    /// Convert and apply diagnostics. Returns `true` if anything changed.
    fn apply_diagnostics(
        &mut self,
        key: &ServiceKey,
        uri: &ide_languages::lsp::lsp_types::Uri,
        version: Option<i32>,
        diagnostics: Vec<ide_languages::lsp::lsp_types::Diagnostic>,
    ) -> bool {
        // Late results from a service the document no longer uses (for
        // example after revoking trust) are dropped.
        let Some(doc) = self
            .documents
            .values_mut()
            .find(|d| d.uri.as_ref() == Some(uri) && d.service.as_ref() == Some(key))
        else {
            return false;
        };
        let freshness = match version {
            Some(v) if v != doc.lsp_version() => return false, // stale
            Some(v) => DiagnosticsFreshness::Versioned {
                version: v,
                mapped: false,
            },
            None => DiagnosticsFreshness::Unversioned,
        };
        let text = &doc.text;
        let mut invalid = 0usize;
        let converted: Vec<DocumentDiagnostic> = diagnostics
            .into_iter()
            .filter_map(|d| {
                // Strict: a range outside the text is reported, not clamped
                // onto some other code.
                let start = text.checked_utf16_to_char(to_utf16(d.range.start));
                let end = text.checked_utf16_to_char(to_utf16(d.range.end));
                match (start, end) {
                    (Some(start), Some(end)) if start <= end => Some(DocumentDiagnostic {
                        range: start..end,
                        severity: Severity::from_lsp(d.severity),
                        message: d.message,
                        source: d.source,
                    }),
                    _ => {
                        invalid += 1;
                        None
                    }
                }
            })
            .collect();
        if invalid > 0 {
            log::warn!(
                "{}: ignored {invalid} diagnostic(s) with positions outside the document",
                key.server_id
            );
        }
        doc.diagnostics = converted;
        doc.diagnostics_freshness = freshness;
        true
    }

    /// Put the caret at an LSP position, if it exists in the document.
    pub(crate) fn reveal(
        &mut self,
        id: DocumentId,
        position: Utf16Position,
        events: &mut Vec<IdeEvent>,
    ) {
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        match doc.text.checked_utf16_to_char(position) {
            Some(offset) => doc.selection = Selection::caret(offset),
            None => events.push(IdeEvent::Notice(Notice::Warning(format!(
                "The position is outside {}",
                doc.file_name()
            )))),
        }
    }

    /// True while a document's highlights are behind its text.
    pub fn has_pending_syntax(&self) -> bool {
        self.documents.values().any(|d| {
            d.syntax
                .as_ref()
                .is_some_and(|s| !s.is_current(d.revision().0))
        })
    }

    /// Block until the syntax worker has caught up and its results are
    /// applied (tests and headless tools; the UI never calls this).
    /// Returns `false` on timeout.
    pub fn wait_for_syntax(&mut self, timeout: Duration) -> bool {
        let done = self.syntax.wait_idle(timeout);
        self.apply_syntax_updates();
        done
    }

    /// Block until every background file job has finished, applying the
    /// results (tests and headless tools). Returns the resulting events.
    pub fn wait_for_background(&mut self, timeout: Duration) -> Vec<IdeEvent> {
        let deadline = Instant::now() + timeout;
        let mut events = Vec::new();
        while self.background.in_flight() > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let done = self.background.take_blocking(deadline - now);
            self.apply_job_results(done, &mut events);
        }
        events
    }

    /// Test hook: keep one background worker busy for `duration`, standing
    /// in for a slow disk or network share.
    #[doc(hidden)]
    pub fn occupy_background_for_test(&mut self, duration: Duration) {
        let _ = self.background.submit(Job::Delay(duration));
    }

    /// Test hook: keep the scan worker busy for `duration`, standing in
    /// for a slow search.
    #[doc(hidden)]
    pub fn occupy_scans_for_test(&mut self, duration: Duration) {
        let _ = self.background.submit(Job::DelayScan(duration));
    }

    /// Start an agent listing or search on the scan pool for `call`.
    pub(crate) fn start_agent_scan(
        &mut self,
        call: u64,
        job: crate::ai_tools::ScanJob,
    ) -> Result<(), Busy> {
        self.cancel_agent_scan(call);
        let flag = job.cancel_flag();
        let id = self.background.submit(Job::AgentScan(job))?;
        self.jobs.insert(
            id,
            PendingJob::AgentScan {
                call,
                epoch: self.permission_epoch,
            },
        );
        self.agent_scans.running.insert(call, (id, flag));
        Ok(())
    }

    /// The finished scan for `call`, once.
    pub(crate) fn take_agent_scan(
        &mut self,
        call: u64,
    ) -> Option<Result<ide_ai::tools::ToolOutput, ide_ai::tools::ToolError>> {
        self.agent_scans.done.remove(&call)
    }

    /// Stop a scan: skipped if not started, told to stop if running. Its
    /// result is dropped.
    pub(crate) fn cancel_agent_scan(&mut self, call: u64) {
        self.agent_scans.done.remove(&call);
        if let Some((id, flag)) = self.agent_scans.running.remove(&call) {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            self.background.cancel(id);
        }
    }

    /// Stop every running scan after a workspace or permission change.
    /// Each call gets a stale error (a host still polling learns why), and
    /// finished results not yet taken are replaced by it too.
    fn cancel_agent_scans(&mut self) {
        let calls: Vec<u64> = self
            .agent_scans
            .running
            .keys()
            .chain(self.agent_scans.done.keys())
            .copied()
            .collect();
        for call in calls {
            self.cancel_agent_scan(call);
            self.agent_scans.done.insert(
                call,
                Err(ide_ai::tools::ToolError::new(
                    ide_ai::tools::ToolErrorKind::Stale,
                    "the workspace or its permissions changed during the scan",
                )),
            );
        }
    }

    /// Agent scans started and not yet finished.
    pub fn agent_scans_running(&self) -> usize {
        self.agent_scans.running.len()
    }

    /// Bytes held by background writes (saves, recovery) and reserved by
    /// background reads whose results were not yet applied.
    pub fn background_bytes(&self) -> (usize, usize) {
        self.background.held_bytes()
    }

    /// Background file jobs not yet finished and applied.
    pub fn background_jobs(&self) -> usize {
        self.background.in_flight()
    }

    /// When `poll` next needs to run for timers (idle eviction, restarts).
    pub fn next_wakeup(&self) -> Option<Instant> {
        [
            self.services.next_deadline(),
            self.semantics_deadline(),
            self.debug.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    // ---- commands, themes, extensions -----------------------------------------

    /// Execute a command by id against the active document.
    pub fn execute_command(
        &mut self,
        id: &str,
        active: Option<DocumentId>,
    ) -> Result<CommandOutcome, String> {
        let descriptor = self
            .commands
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown command `{id}`"))?;
        if let CommandHandler::Action(action) = descriptor.handler {
            return match action {
                CommandAction::InsertText(text) => {
                    let doc = active.ok_or("open a document first")?;
                    self.edit(doc, EditCommand::Insert(text));
                    Ok(CommandOutcome::Done)
                }
                CommandAction::SetEditorTheme(theme) => {
                    let qualified = if theme.contains('/') || theme.starts_with("builtin.") {
                        theme
                    } else {
                        let extension = match &descriptor.source {
                            crate::commands::CommandSource::Extension(ext) => ext.clone(),
                            crate::commands::CommandSource::BuiltIn => String::new(),
                        };
                        format!("{extension}/{theme}")
                    };
                    self.set_theme(&qualified)?;
                    Ok(CommandOutcome::Done)
                }
            };
        }
        let need = || active.ok_or_else(|| "open a document first".to_owned());
        match id {
            ids::SAVE => {
                let doc = need()?;
                self.save(doc).map_err(|e| e.to_string())?;
            }
            ids::SAVE_ALL => {
                let errors = self.save_all();
                if !errors.is_empty() {
                    return Err(errors
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("\n"));
                }
            }
            ids::UNDO => self.undo(need()?),
            ids::REDO => self.redo(need()?),
            ids::SELECT_ALL => self.select_all(need()?),
            ids::TOGGLE_THEME => self.toggle_theme(),
            ids::TRUST_WORKSPACE => self.set_workspace_trust(true)?,
            ids::RESTRICT_WORKSPACE => self.set_workspace_trust(false)?,
            ids::ALLOW_SHARING => self.set_workspace_sharing(true)?,
            ids::DENY_SHARING => self.set_workspace_sharing(false)?,
            ids::GOTO_DEFINITION => self.goto_definition(need()?)?,
            ids::FIND_REFERENCES => self.find_references(need()?)?,
            ids::FORMAT_DOCUMENT => self.format_document(need()?)?,
            ids::RENAME_SYMBOL => self.prepare_rename(need()?)?,
            ids::QUICK_FIX => self.request_code_actions(need()?)?,
            ids::TRIGGER_SUGGEST => self.request_completion(
                need()?,
                ide_languages::lsp::semantic::CompletionTrigger::Invoked,
            )?,
            ids::SIGNATURE_HELP => self.request_signature_help(need()?, None, false)?,
            ids::SHOW_HOVER => {
                let id = need()?;
                let head = self.documents.get(&id).map_or(0, |d| d.selection.head);
                self.request_hover(id, head)?;
            }
            ids::RESTART_SERVERS => self.restart_language_services(),
            _ => return Ok(CommandOutcome::NotHandledByCore),
        }
        Ok(CommandOutcome::Done)
    }

    pub fn set_theme(&mut self, id: &str) -> Result<(), String> {
        let theme = self
            .themes
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| format!("theme `{id}` is not available"))?;
        self.theme = theme;
        self.settings.theme = Some(id.to_owned());
        self.persist_settings();
        Ok(())
    }

    /// Switch between the built-in light and dark themes.
    pub fn toggle_theme(&mut self) {
        let next = match self.theme.variant() {
            ThemeVariant::Dark => theme::BUILTIN_LIGHT,
            ThemeVariant::Light => theme::BUILTIN_DARK,
        };
        let _ = self.set_theme(next);
    }

    pub fn set_extension_enabled(&mut self, id: &str, enabled: bool) -> Result<(), String> {
        if self.extensions.set_enabled(id, enabled)? {
            if enabled {
                self.settings.disabled_extensions.remove(id);
            } else {
                self.settings.disabled_extensions.insert(id.to_owned());
            }
            self.persist_settings();
            self.rebuild_contributions();
        }
        Ok(())
    }

    fn persist_settings(&mut self) {
        if let Err(err) = self.settings.save(&self.paths.settings()) {
            self.notices.push(Notice::Error(err.to_string()));
        }
    }

    /// Recompute languages, themes, decorations, commands and settings from
    /// the active extensions, then move open documents to their new
    /// languages and stop language work no active language owns.
    fn rebuild_contributions(&mut self) {
        let contributions = self.extensions.active_contributions();

        let mut languages = self.base_languages.clone();
        for contributed in &contributions.languages {
            let item = &contributed.item;
            let warn = |notices: &mut Vec<Notice>, message: String| {
                notices.push(Notice::Warning(format!(
                    "{}: language `{}`: {message}",
                    contributed.extension_id, item.id
                )));
            };
            let grammar = match item
                .grammar
                .as_deref()
                .map(|g| (g, GrammarId::from_name(g)))
            {
                Some((name, None)) => {
                    warn(&mut self.notices, format!("unknown grammar `{name}`"));
                    None
                }
                Some((_, grammar)) => grammar,
                None => None,
            };
            let contract = item.provider_contract.unwrap_or(1);
            if contract > PROVIDER_CONTRACT_VERSION {
                warn(
                    &mut self.notices,
                    format!(
                        "needs provider contract {contract}, this build provides {PROVIDER_CONTRACT_VERSION}"
                    ),
                );
                continue;
            }
            let references = item
                .providers
                .iter()
                .map(|(role, id)| (role_from_label(role), id.to_owned()))
                .collect();
            let providers = match self.providers.resolve(&references) {
                Ok(providers) => providers,
                Err(err) => {
                    // Isolated: this language is skipped, others load.
                    warn(&mut self.notices, err.to_string());
                    continue;
                }
            };
            let server = match providers.get(ProviderRole::Semantic) {
                Some(id) => match self.providers.get(id).map(|p| p.semantic()) {
                    Some(Ok(config)) => Some(config.server),
                    Some(Err(err)) => {
                        warn(&mut self.notices, err.to_string());
                        None
                    }
                    None => None,
                },
                None => None,
            };
            let definition = LanguageDefinition {
                id: LanguageId::new(&item.id),
                name: item.name.clone(),
                extensions: item.extensions.clone(),
                file_names: item.file_names.clone(),
                grammar,
                server,
                providers,
                source: DefinitionSource::Extension(contributed.extension_id.clone()),
            };
            if let Err(err) = languages.register(definition) {
                self.notices.push(Notice::Warning(format!(
                    "{}: {err}",
                    contributed.extension_id
                )));
            }
        }
        for (language, server) in &self.server_overrides {
            languages.set_server(language, server.clone());
        }
        let providers_changed = provider_set(&self.languages) != provider_set(&languages);
        self.languages = languages;
        self.settings_contributions = contributions.settings.clone();
        if providers_changed {
            self.providers_generation += 1;
            if !matches!(self.projects, ProjectsState::NotRequested) {
                self.cancel_discovery();
                // Re-run with the new providers; lazily requested before.
                let _ = self.request_projects();
            }
        }
        self.apply_language_changes();

        let mut themes = vec![theme::builtin_dark(), theme::builtin_light()];
        for contributed in &contributions.themes {
            let (theme, unknown) = theme::from_contribution(contributed);
            if !unknown.is_empty() {
                self.notices.push(Notice::Warning(format!(
                    "{}: ignored unknown theme keys {}",
                    contributed.extension_id,
                    unknown.join(", ")
                )));
            }
            themes.push(theme);
        }
        self.themes = themes;
        let wanted = self
            .settings
            .theme
            .clone()
            .unwrap_or_else(|| self.profile.theme.clone());
        self.theme = self
            .themes
            .iter()
            .find(|t| t.id == wanted)
            .or_else(|| self.themes.iter().find(|t| t.id == self.profile.theme))
            .cloned()
            .unwrap_or_else(theme::builtin_dark);

        self.decorators.clear();
        for contributed in &contributions.decorations {
            match PatternDecorationProvider::from_contribution(contributed) {
                Ok(provider) => self.decorators.push(Box::new(provider)),
                Err(err) => self.notices.push(Notice::Warning(format!(
                    "{}: {err}",
                    contributed.extension_id
                ))),
            }
        }
        self.commands.set_extension_commands(&contributions);
        self.rebuild_keymap();
    }

    /// Effective shortcuts from the defaults and `[keybindings]`.
    pub fn keymap(&self) -> &crate::keybindings::Keymap {
        &self.keymap
    }

    fn rebuild_keymap(&mut self) {
        let (keymap, warnings) =
            crate::keybindings::Keymap::build(&self.settings.keybindings, |id| {
                self.commands.get(id).is_some()
            });
        self.notices
            .extend(warnings.into_iter().map(Notice::Warning));
        self.commands.apply_keymap(&keymap);
        self.keymap = keymap;
    }

    /// Re-detect open documents' languages and stop language services that
    /// no active language uses any more. Edits are never touched.
    fn apply_language_changes(&mut self) {
        let wanted: BTreeSet<String> = self
            .languages
            .iter()
            .filter_map(|l| l.server.as_ref().map(|s| s.id.clone()))
            .collect();
        let ids: Vec<_> = self.documents.keys().copied().collect();
        let mut orphaned = BTreeSet::new();
        for id in ids {
            let doc = self.documents.get_mut(&id).expect("listed");
            let language = self.languages.detect(&doc.path);
            let (new_id, grammar) = (language.id.clone(), language.grammar);
            let server = language.server.as_ref().map(|s| s.id.clone());
            let changed = doc.language != new_id;
            let stale_service = doc
                .service
                .as_ref()
                .is_some_and(|key| changed || server.as_deref() != Some(key.server_id.as_str()));
            if stale_service {
                let key = doc.service.take().expect("checked");
                if let Some(uri) = &doc.uri {
                    self.services.close_document(&key, uri);
                }
                doc.diagnostics.clear();
                doc.diagnostics_freshness = DiagnosticsFreshness::None;
                orphaned.insert(key);
            }
            if changed {
                doc.language = new_id;
                self.start_syntax(id, grammar);
            }
        }
        for status in self.services.statuses() {
            if !wanted.contains(&status.key.server_id) {
                orphaned.insert(status.key);
            }
        }
        for key in orphaned {
            if !wanted.contains(&key.server_id) {
                self.reset_semantics();
                self.clear_stored_diagnostics(&key.server_id);
                self.services.stop(&key);
            }
        }
        let ids: Vec<_> = self.documents.keys().copied().collect();
        for id in ids {
            self.attach_service(id);
        }
    }

    /// Settings declared by active extensions.
    pub fn contributed_settings(&self) -> &[Contributed<SettingContribution>] {
        &self.settings_contributions
    }

    /// Stop language services, waiting briefly for orderly shutdown.
    pub fn shutdown(&mut self) {
        self.debug.shutdown();
        self.prediction.shutdown();
        self.close_all_terminals();
        self.shutdown_tasks(Duration::from_secs(2));
        self.services.shutdown_all(Duration::from_secs(2));
    }

    /// Caret position for display (one-based line and column).
    pub fn caret_display(&self, id: DocumentId) -> Option<(usize, usize)> {
        let doc = self.documents.get(&id)?;
        let TextPosition { line, column } = doc.text.char_to_position(doc.selection.head);
        Some((line + 1, column + 1))
    }

    /// Paths of open documents that are dirty, for exit confirmation.
    pub fn unsaved_paths(&self) -> Vec<PathBuf> {
        self.documents
            .values()
            .filter(|d| d.is_dirty())
            .map(|d| d.path.clone())
            .collect()
    }
}

impl Drop for Ide {
    fn drop(&mut self) {
        self.debug.shutdown();
        self.prediction.shutdown();
        self.shutdown_tasks(Duration::from_millis(500));
        self.services.shutdown_all(Duration::from_millis(500));
    }
}

fn role_from_label(label: &str) -> ProviderRole {
    ProviderRole::ALL
        .into_iter()
        .find(|role| role.label() == label)
        .expect("manifest roles match provider roles")
}

/// Which providers the languages use, to notice when discovery is stale.
fn provider_set(languages: &LanguageRegistry) -> Vec<LanguageProviders> {
    languages.iter().map(|l| l.providers.clone()).collect()
}

fn acknowledged(version: Option<ExternalVersion>) -> Option<Fingerprint> {
    match version {
        Some(ExternalVersion::Present(fingerprint)) => Some(fingerprint),
        _ => None,
    }
}

fn to_utf16(position: ide_languages::lsp::lsp_types::Position) -> Utf16Position {
    Utf16Position {
        line: position.line,
        character: position.character,
    }
}
