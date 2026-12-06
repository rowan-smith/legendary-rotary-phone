//! Python providers: projects and packages, interpreter selection,
//! interpreter tasks (run a package, pytest, unittest) with structured
//! results, Pyright settings and the debugpy launch plan.
//!
//! Nothing here runs Python to discover anything. Projects come from
//! `pyproject.toml`/`setup.py`/`setup.cfg` and package folders; virtual
//! environments are recognised by their files (`pyvenv.cfg`, the
//! interpreter, `site-packages`), and their version is read from
//! `pyvenv.cfg`. An environment inside the workspace is used only after the
//! user selects it, because running it runs workspace files.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use super::bundled::read_small_toml;
use super::{
    CancelToken, DebugConfig, DebugRequest, Invocation, LanguageProvider, LaunchPlan, OutputParser,
    OutputStream, ParsedItem, ProjectDescriptor, ProjectTarget, ProviderError, ProviderId,
    ProviderRole, RootMarker, TargetKind, TaskAction, TaskDescriptor, TaskDiagnostic, TaskPlan,
    TaskSeverity, TestOutcome, TestResult, ToolchainCandidate, ToolchainRequest, ToolchainStatus,
    WorkspaceSnapshot, find_on_path,
};
use crate::language::LanguageId;

/// Conventional environment folders, in order of preference.
const VENV_DIRS: &[&str] = &[".venv", "venv", "env"];
/// Largest JUnit XML read.
const MAX_JUNIT: u64 = 16 * 1024 * 1024;
const MAX_XML_NODES: u32 = 500_000;
/// Largest `pyvenv.cfg` read.
const MAX_CFG: u64 = 64 * 1024;
const MAX_TASKS: usize = 100;

fn id(text: &str) -> ProviderId {
    ProviderId::parse(text).expect("bundled provider ids are valid")
}

/// The program name used when no interpreter is selected.
pub(crate) fn default_python() -> &'static str {
    if cfg!(windows) { "python" } else { "python3" }
}

// ---- projects -----------------------------------------------------------------

const PYTHON_MARKERS: &[RootMarker] = &[
    RootMarker::File("pyproject.toml"),
    RootMarker::File("setup.py"),
    RootMarker::File("setup.cfg"),
];

#[derive(Debug)]
pub(crate) struct PythonProjects {
    id: ProviderId,
}

impl PythonProjects {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.python/project"),
        }
    }
}

fn join(dir: &str, rest: &str) -> String {
    if dir.is_empty() {
        rest.to_owned()
    } else if rest.is_empty() {
        dir.to_owned()
    } else {
        format!("{dir}/{rest}")
    }
}

/// A project's targets: the distribution, import packages (flat or `src`
/// layout), runnable packages (with `__main__.py`) and the test folder.
fn python_targets(root: &Path, dir: &str, files: &HashSet<&str>) -> Vec<ProjectTarget> {
    let mut targets = Vec::new();
    let manifest = read_small_toml(&root.join(join(dir, "pyproject.toml")));
    let mut unresolved = Vec::new();
    if let Some(table) = &manifest {
        if let Some(name) = table
            .get("project")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
        {
            let requires = table
                .get("project")
                .and_then(|p| p.get("requires-python"))
                .and_then(toml::Value::as_str)
                .map(|r| format!("python{r}"));
            targets.push(ProjectTarget {
                name: name.to_owned(),
                kind: TargetKind::Package,
                package: Some(".".into()),
                frameworks: requires.into_iter().collect(),
                ..Default::default()
            });
        }
        if table
            .get("project")
            .and_then(|p| p.get("dynamic"))
            .and_then(toml::Value::as_array)
            .is_some_and(|d| !d.is_empty())
        {
            unresolved.push("some project metadata is computed by the build backend".into());
        }
    } else if files.contains(join(dir, "setup.py").as_str()) {
        unresolved.push("setup.py is never run, so its metadata is unknown".into());
    }
    // Import packages: folders with __init__.py directly under the project
    // or under src/.
    let mut packages: BTreeSet<(String, String)> = BTreeSet::new();
    for base in ["", "src"] {
        let prefix = join(dir, base);
        let prefix = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        };
        for file in files.iter().filter_map(|f| f.strip_prefix(prefix.as_str())) {
            if let Some((name, "__init__.py")) = file.split_once('/')
                && !matches!(name, "tests" | "test")
                && !name.starts_with('.')
            {
                packages.insert((name.to_owned(), join(base, name)));
            }
        }
    }
    for (name, rel) in &packages {
        let runnable = files.contains(join(dir, &format!("{rel}/__main__.py")).as_str());
        targets.push(ProjectTarget {
            name: name.clone(),
            kind: if runnable {
                TargetKind::Binary
            } else {
                TargetKind::Library
            },
            package: Some(rel.clone()),
            ..Default::default()
        });
    }
    let has_tests = ["tests", "test"].iter().find(|t| {
        let prefix = format!("{}/", join(dir, t));
        files.iter().any(|f| {
            f.strip_prefix(prefix.as_str()).is_some_and(|rest| {
                let file = rest.rsplit('/').next().unwrap_or(rest);
                file.ends_with(".py") && (file.starts_with("test_") || file.ends_with("_test.py"))
            })
        })
    });
    if let Some(folder) = has_tests {
        targets.push(ProjectTarget {
            name: (*folder).to_owned(),
            kind: TargetKind::Test,
            package: Some((*folder).to_owned()),
            ..Default::default()
        });
    }
    if let Some(first) = targets
        .first_mut()
        .filter(|t| t.kind == TargetKind::Package)
    {
        first.unresolved = unresolved;
    } else if !unresolved.is_empty() {
        // No [project] table: the distribution still exists (setup.py or a
        // dynamic backend), so it is listed first with what is unknown.
        targets.insert(
            0,
            ProjectTarget {
                name: dir
                    .rsplit('/')
                    .next()
                    .filter(|n| !n.is_empty())
                    .unwrap_or(".")
                    .to_owned(),
                kind: TargetKind::Package,
                package: Some(".".into()),
                unresolved,
                ..Default::default()
            },
        );
    }
    targets
}

impl LanguageProvider for PythonProjects {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Project]
    }
    fn root_markers(&self) -> &[RootMarker] {
        PYTHON_MARKERS
    }
    fn discover_projects(
        &self,
        snapshot: &WorkspaceSnapshot,
        cancel: &CancelToken,
    ) -> Result<Vec<ProjectDescriptor>, ProviderError> {
        let files: HashSet<&str> = snapshot.files().map(|e| e.path.as_str()).collect();
        let mut dirs = BTreeSet::new();
        for entry in snapshot.files() {
            cancel.check()?;
            if PYTHON_MARKERS.iter().any(|m| m.matches(entry.file_name())) {
                dirs.insert(entry.folder().to_owned());
            }
        }
        Ok(dirs
            .into_iter()
            .map(|dir| ProjectDescriptor {
                id: format!("{}#{}", self.id, if dir.is_empty() { "." } else { &dir }),
                provider: self.id.clone(),
                root: snapshot.absolute(&dir),
                language: LanguageId::new("python"),
                toolchain: None,
                targets: python_targets(&snapshot.root, &dir, &files),
            })
            .collect())
    }
}

// ---- interpreters ---------------------------------------------------------------

/// What the files of a virtual environment say about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Venv {
    pub dir: PathBuf,
    pub python: PathBuf,
    pub version: Option<String>,
    pub problem: Option<String>,
}

fn venv_python(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        dir.join("Scripts").join("python.exe")
    } else {
        dir.join("bin").join("python")
    }
}

fn read_cfg(dir: &Path) -> Option<BTreeMap<String, String>> {
    let path = dir.join("pyvenv.cfg");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_CFG {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    Some(
        text.lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
            .collect(),
    )
}

/// The environment whose interpreter is `python`, if it is one.
pub(crate) fn venv_of(python: &Path) -> Option<PathBuf> {
    let dir = python.parent()?.parent()?;
    dir.join("pyvenv.cfg").is_file().then(|| dir.to_path_buf())
}

/// Inspect `dir` as a virtual environment without running it.
pub(crate) fn inspect_venv(dir: &Path) -> Option<Venv> {
    let cfg = read_cfg(dir)?;
    let python = venv_python(dir);
    let version = cfg
        .get("version_info")
        .or_else(|| cfg.get("version"))
        .cloned();
    let problem = if !python.exists() {
        Some(format!("{} is missing", python.display()))
    } else if std::fs::canonicalize(&python).is_err() {
        Some(format!(
            "{} points to an interpreter that no longer exists",
            python.display()
        ))
    } else {
        cfg.get("home")
            .filter(|home| !Path::new(home).is_dir())
            .map(|home| {
                format!("its base interpreter folder {home} is gone; recreate the environment")
            })
    };
    Some(Venv {
        dir: dir.to_path_buf(),
        python,
        version,
        problem,
    })
}

/// Whether `module` is installed in the environment (a package folder or
/// module file in its `site-packages`). `None` when it cannot be told
/// without running Python (not an environment).
pub(crate) fn venv_has(venv: &Path, module: &str) -> Option<bool> {
    let lib = if cfg!(windows) {
        venv.join("Lib")
    } else {
        venv.join("lib")
    };
    let mut site_dirs = Vec::new();
    if cfg!(windows) {
        site_dirs.push(lib.join("site-packages"));
    } else {
        for entry in std::fs::read_dir(&lib).ok()?.flatten().take(16) {
            if entry.file_name().to_string_lossy().starts_with("python") {
                site_dirs.push(entry.path().join("site-packages"));
            }
        }
    }
    let found = site_dirs
        .iter()
        .any(|site| site.join(module).is_dir() || site.join(format!("{module}.py")).is_file());
    // An environment that also sees the base interpreter's packages may
    // have the module there; that is not known without running it.
    let shares_base = std::fs::read_to_string(venv.join("pyvenv.cfg")).is_ok_and(|cfg| {
        cfg.lines().any(|l| {
            l.split_once('=').is_some_and(|(k, v)| {
                k.trim() == "include-system-site-packages" && v.trim() == "true"
            })
        })
    });
    if !found && shares_base {
        return None;
    }
    Some(found)
}

#[derive(Debug)]
pub(crate) struct PythonToolchain {
    id: ProviderId,
}

impl PythonToolchain {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.python/toolchain"),
        }
    }
}

/// Lexically absolute, without resolving links (a venv's `python` is a
/// link to the base interpreter, and resolving it would leave the venv).
fn absolute(path: &Path, base: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

impl LanguageProvider for PythonToolchain {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Toolchain]
    }

    fn toolchain_candidates(
        &self,
        project: &ProjectDescriptor,
        path_var: Option<&std::ffi::OsStr>,
    ) -> Vec<super::ToolchainCandidate> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for dir in project.root.ancestors().take(3) {
            for name in VENV_DIRS {
                if let Some(venv) = inspect_venv(&dir.join(name))
                    && seen.insert(venv.python.clone())
                {
                    let where_ = dir
                        .strip_prefix(&project.root)
                        .ok()
                        .filter(|d| d.as_os_str().is_empty())
                        .map_or_else(|| venv.dir.display().to_string(), |_| (*name).to_owned());
                    out.push(ToolchainCandidate {
                        label: match &venv.version {
                            Some(v) => format!("{where_} (Python {v})"),
                            None => where_,
                        },
                        path: venv.python,
                        problem: venv.problem,
                    });
                }
            }
        }
        for name in ["python3", "python"] {
            if let Some(path) = find_on_path(name, path_var)
                && seen.insert(path.clone())
            {
                out.push(ToolchainCandidate {
                    label: format!("{name} on PATH"),
                    path,
                    problem: None,
                });
            }
        }
        out
    }

    fn validate_toolchain(
        &self,
        project: &ProjectDescriptor,
        path: &Path,
    ) -> Result<PathBuf, ProviderError> {
        let path = absolute(path, &project.root);
        let canonical = std::fs::canonicalize(&path).map_err(|e| {
            ProviderError::Invalid(format!("{} cannot be used: {e}", path.display()))
        })?;
        if !canonical.is_file() {
            return Err(ProviderError::Invalid(format!(
                "{} is not a program",
                path.display()
            )));
        }
        let name = canonical
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if !name.starts_with("python") && !name.starts_with("pypy") {
            return Err(ProviderError::Invalid(format!(
                "{} does not look like a Python interpreter",
                path.display()
            )));
        }
        if let Some(problem) = venv_of(&path)
            .and_then(|v| inspect_venv(&v))
            .and_then(|v| v.problem)
        {
            return Err(ProviderError::Invalid(format!(
                "the environment is broken: {problem}"
            )));
        }
        Ok(path)
    }

    fn discover_toolchain(
        &self,
        request: &ToolchainRequest,
        cancel: &CancelToken,
    ) -> Result<ToolchainStatus, ProviderError> {
        cancel.check()?;
        let project = request.project.as_ref();
        if let Some(selected) = project.and_then(|p| p.toolchain.clone()) {
            if std::fs::canonicalize(&selected).is_err() {
                return Ok(ToolchainStatus::Missing {
                    name: "python".into(),
                    guidance: format!(
                        "The selected interpreter {} no longer exists. Select another one; Sorite never creates environments or installs packages.",
                        selected.display()
                    ),
                });
            }
            let venv = venv_of(&selected).and_then(|v| inspect_venv(&v));
            if let Some(problem) = venv.as_ref().and_then(|v| v.problem.clone()) {
                return Ok(ToolchainStatus::Missing {
                    name: "python".into(),
                    guidance: format!("The selected environment is broken: {problem}."),
                });
            }
            return Ok(ToolchainStatus::Found {
                name: "python".into(),
                path: selected,
                version: Some(match venv.and_then(|v| v.version) {
                    Some(v) => format!("{v} (selected environment)"),
                    None => "selected".into(),
                }),
            });
        }
        let found = [default_python(), "python"]
            .iter()
            .find_map(|name| find_on_path(name, request.path_var.as_deref()));
        let hint = project
            .and_then(|p| {
                VENV_DIRS
                    .iter()
                    .find(|d| p.root.join(d).join("pyvenv.cfg").is_file())
            })
            .map(|d| format!(" A {d} environment is in the project; select it to use it."))
            .unwrap_or_default();
        Ok(match found {
            Some(path) => ToolchainStatus::Found {
                name: "python".into(),
                path,
                version: Some(format!("from PATH, not selected.{hint}")),
            },
            None => ToolchainStatus::Missing {
                name: "python".into(),
                guidance: format!(
                    "Python 3 was not found on PATH. Install it (https://www.python.org/downloads/) or select an interpreter.{hint} Sorite never creates environments or installs packages."
                ),
            },
        })
    }
}

// ---- semantic settings --------------------------------------------------------------

/// Pyright with the project's interpreter and import roots.
#[derive(Debug)]
pub(crate) struct PyrightSemantic {
    id: ProviderId,
}

impl PyrightSemantic {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.python/pyright"),
        }
    }
}

impl LanguageProvider for PyrightSemantic {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Semantic]
    }
    fn semantic(&self) -> Result<super::SemanticConfig, ProviderError> {
        use crate::capability::{Capability, CapabilitySet};
        Ok(super::SemanticConfig {
            server: crate::lsp::ServerConfig::pyright(),
            capabilities: CapabilitySet::empty()
                .with(Capability::Diagnostics)
                .with(Capability::Definition),
        })
    }
    /// Pyright reads `python.pythonPath` and `python.analysis.*` through
    /// `workspace/configuration` (documented in its settings reference).
    fn server_settings(&self, project: &ProjectDescriptor) -> Option<Value> {
        let mut python = json!({
            "analysis": {
                "autoSearchPaths": true,
                "diagnosticMode": "openFilesOnly",
                "useLibraryCodeForTypes": true,
            }
        });
        if let Some(interpreter) = &project.toolchain {
            python["pythonPath"] = Value::from(interpreter.to_string_lossy().into_owned());
        }
        Some(json!({ "python": python }))
    }
}

// ---- tasks ----------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct PythonTasks {
    id: ProviderId,
}

impl PythonTasks {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.python/tasks"),
        }
    }
}

static RESULTS: AtomicU64 = AtomicU64::new(0);

fn results_file() -> PathBuf {
    std::env::temp_dir().join(format!(
        "axiom-junit-{}-{}.xml",
        std::process::id(),
        RESULTS.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Unbuffered output, no bytecode files written into the project, and the
/// `src` layout on the import path.
fn python_env(project: &ProjectDescriptor) -> BTreeMap<String, String> {
    let mut env = BTreeMap::from([
        ("PYTHONUNBUFFERED".to_owned(), "1".to_owned()),
        ("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned()),
    ]);
    let src = project.root.join("src");
    if project
        .targets
        .iter()
        .any(|t| t.package.as_deref().is_some_and(|p| p.starts_with("src/")))
    {
        env.insert("PYTHONPATH".into(), src.to_string_lossy().into_owned());
    }
    env
}

impl LanguageProvider for PythonTasks {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Tasks]
    }
    fn tasks(&self, project: &ProjectDescriptor) -> Result<Vec<TaskDescriptor>, ProviderError> {
        let task = |id: String, label: String, target: Option<String>, action| TaskDescriptor {
            id,
            label,
            provider: self.id.clone(),
            project: project.id.clone(),
            target,
            action,
        };
        let mut tasks = Vec::new();
        for target in &project.targets {
            match target.kind {
                TargetKind::Binary => tasks.push(task(
                    format!("run:{}", target.name),
                    format!("python -m {}", target.name),
                    Some(target.name.clone()),
                    TaskAction::Run,
                )),
                TargetKind::Test => {
                    let folder = target.package.clone().unwrap_or_else(|| "tests".into());
                    tasks.push(task(
                        "test:pytest".into(),
                        format!("pytest {folder}"),
                        Some(folder.clone()),
                        TaskAction::Test,
                    ));
                    tasks.push(task(
                        "test:unittest".into(),
                        format!("unittest discover {folder}"),
                        Some(folder),
                        TaskAction::Test,
                    ));
                }
                _ => {}
            }
        }
        tasks.truncate(MAX_TASKS);
        Ok(tasks)
    }

    fn resolve_task(
        &self,
        project: &ProjectDescriptor,
        task: &TaskDescriptor,
    ) -> Result<TaskPlan, ProviderError> {
        let unknown = || ProviderError::Invalid(format!("unknown Python task `{}`", task.id));
        let program = project
            .toolchain
            .clone()
            .unwrap_or_else(|| PathBuf::from(default_python()));
        let test_folder = || {
            project
                .targets
                .iter()
                .find(|t| t.kind == TargetKind::Test)
                .and_then(|t| t.package.clone())
                .ok_or_else(unknown)
        };
        let (args, parser): (Vec<String>, PythonParser) = match task.id.split_once(':') {
            Some(("run", name)) => {
                if !project
                    .targets
                    .iter()
                    .any(|t| t.kind == TargetKind::Binary && t.name == name)
                {
                    return Err(unknown());
                }
                (vec!["-m".into(), name.into()], PythonParser::default())
            }
            Some(("test", "pytest")) => {
                let report = results_file();
                (
                    vec![
                        "-m".into(),
                        "pytest".into(),
                        test_folder()?,
                        format!("--junitxml={}", report.display()),
                        "-p".into(),
                        "no:cacheprovider".into(),
                        "-q".into(),
                    ],
                    PythonParser {
                        junit: Some(report),
                        ..PythonParser::default()
                    },
                )
            }
            Some(("test", "unittest")) => {
                let folder = test_folder()?;
                let mut args = vec![
                    "-m".into(),
                    "unittest".into(),
                    "discover".into(),
                    "-v".into(),
                    "-s".into(),
                    folder.clone(),
                ];
                // A test package is imported from the project root; a plain
                // folder (no __init__.py, as pytest allows) is its own top
                // level, or unittest refuses to import it.
                if project.root.join(&folder).join("__init__.py").is_file() {
                    args.extend(["-t".into(), ".".into()]);
                }
                (
                    args,
                    PythonParser {
                        unittest: true,
                        ..PythonParser::default()
                    },
                )
            }
            _ => return Err(unknown()),
        };
        Ok(TaskPlan {
            invocation: Invocation {
                program,
                args,
                cwd: project.root.clone(),
                env: python_env(project),
            },
            parser: Box::new(parser),
        })
    }
}

// ---- output parsing ---------------------------------------------------------------------

/// A failed test's message and innermost frame.
type FailureDetail = (Option<String>, Option<(PathBuf, u32)>);

/// Tracebacks (as problems), unittest's verbose lines, and pytest's JUnit
/// XML report.
#[derive(Debug, Default)]
pub struct PythonParser {
    /// pytest's report, read and removed at the end.
    junit: Option<PathBuf>,
    unittest: bool,
    /// The innermost `File "...", line N` of the traceback being read.
    frame: Option<(PathBuf, u32)>,
    in_traceback: bool,
    /// unittest: name → outcome, in order.
    results: Vec<(String, TestOutcome)>,
    /// unittest: failure section being read, and the details found.
    section: Option<String>,
    details: BTreeMap<String, FailureDetail>,
    /// A missing test runner.
    missing_module: Option<String>,
}

/// `  File "/path/x.py", line 12, in name`
fn traceback_frame(line: &str) -> Option<(PathBuf, u32)> {
    let rest = line.trim_start().strip_prefix("File \"")?;
    let (path, rest) = rest.split_once("\", line ")?;
    let number: u32 = rest
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((PathBuf::from(path), number))
}

/// `test_name (module.Class.test_name) ... ok`
fn unittest_line(line: &str) -> Option<(String, TestOutcome)> {
    let (head, status) = line.rsplit_once(" ... ")?;
    let name = head
        .rsplit_once(" (")
        .and_then(|(_, inner)| inner.strip_suffix(')'))
        .unwrap_or(head)
        .trim();
    let outcome = match status.trim() {
        "ok" => TestOutcome::Passed,
        "FAIL" | "ERROR" | "unexpected success" => TestOutcome::Failed,
        s if s.starts_with("skipped") || s == "expected failure" => TestOutcome::Skipped,
        _ => return None,
    };
    Some((name.to_owned(), outcome))
}

impl OutputParser for PythonParser {
    fn line(&mut self, _stream: OutputStream, line: &str, out: &mut Vec<ParsedItem>) {
        if line.contains("No module named pytest") {
            self.missing_module = Some("pytest".into());
        }
        if self.unittest {
            if let Some((name, outcome)) = unittest_line(line) {
                self.results.push((name, outcome));
                return;
            }
            for prefix in ["FAIL: ", "ERROR: "] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    let name = rest
                        .rsplit_once(" (")
                        .and_then(|(_, inner)| inner.strip_suffix(')'))
                        .unwrap_or(rest)
                        .trim()
                        .to_owned();
                    self.section = Some(name);
                    self.frame = None;
                    return;
                }
            }
            if let Some(name) = self.section.clone() {
                if let Some(frame) = traceback_frame(line) {
                    self.frame = Some(frame);
                } else if !line.starts_with(' ')
                    && !line.starts_with("Traceback")
                    && !line.starts_with('-')
                    && !line.is_empty()
                {
                    // `AssertionError: 2 != 3` ends the section.
                    self.details
                        .insert(name, (Some(line.to_owned()), self.frame.take()));
                    self.section = None;
                }
                return;
            }
        }
        // An uncaught exception in a program.
        if line.starts_with("Traceback (most recent call last):") {
            self.in_traceback = true;
            self.frame = None;
        } else if self.in_traceback {
            if let Some(frame) = traceback_frame(line) {
                self.frame = Some(frame);
            } else if !line.starts_with(' ') && !line.is_empty() {
                self.in_traceback = false;
                if let Some((path, number)) = self.frame.take() {
                    out.push(ParsedItem::Diagnostic(TaskDiagnostic {
                        path,
                        line: number,
                        column: None,
                        severity: TaskSeverity::Error,
                        message: line.to_owned(),
                    }));
                }
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<ParsedItem>) {
        if let Some(module) = self.missing_module.take() {
            out.push(ParsedItem::Diagnostic(TaskDiagnostic {
                path: PathBuf::new(),
                line: 0,
                column: None,
                severity: TaskSeverity::Error,
                message: format!(
                    "{module} is not installed for the selected interpreter. Install it yourself (for example `python -m pip install {module}` in your environment) or use the unittest task; Sorite never installs packages."
                ),
            }));
        }
        for (name, outcome) in std::mem::take(&mut self.results) {
            let (message, location) = self.details.remove(&name).unwrap_or_default();
            out.push(ParsedItem::Test(TestResult {
                name,
                outcome,
                message,
                location: if outcome == TestOutcome::Failed {
                    location
                } else {
                    None
                },
            }));
        }
        let Some(report) = self.junit.take() else {
            return;
        };
        let text = std::fs::symlink_metadata(&report)
            .ok()
            .filter(|m| m.is_file() && m.len() <= MAX_JUNIT)
            .and_then(|_| std::fs::read_to_string(&report).ok());
        if let Some(text) = text {
            match parse_junit(&text) {
                Ok(results) => out.extend(results.into_iter().map(ParsedItem::Test)),
                Err(err) => out.push(ParsedItem::Malformed(format!("test report: {err}"))),
            }
        }
        if report.starts_with(std::env::temp_dir())
            && report
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("axiom-junit-"))
        {
            let _ = std::fs::remove_file(&report);
        }
    }
}

/// Results from a JUnit XML report (pytest's `--junitxml`), read without
/// DTDs.
pub(crate) fn parse_junit(text: &str) -> Result<Vec<TestResult>, String> {
    let options = roxmltree::ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_XML_NODES,
        entity_resolver: None,
    };
    let doc = roxmltree::Document::parse_with_options(text, options).map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    for case in doc.descendants().filter(|n| n.has_tag_name("testcase")) {
        let name = match (case.attribute("classname"), case.attribute("name")) {
            (Some(class), Some(name)) if !class.is_empty() => format!("{class}.{name}"),
            (_, Some(name)) => name.to_owned(),
            _ => continue,
        };
        let child = |tag: &str| case.children().find(|n| n.has_tag_name(tag));
        let (outcome, detail) = if let Some(node) = child("failure").or_else(|| child("error")) {
            (TestOutcome::Failed, Some(node))
        } else if let Some(node) = child("skipped") {
            (TestOutcome::Skipped, Some(node))
        } else {
            (TestOutcome::Passed, None)
        };
        let message = detail
            .and_then(|n| {
                n.attribute("message")
                    .map(str::to_owned)
                    .or_else(|| n.text().map(str::to_owned))
            })
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty());
        // pytest prints `path/test_x.py:12: AssertionError` in the body.
        let location = detail
            .filter(|_| outcome == TestOutcome::Failed)
            .and_then(|n| n.text())
            .and_then(|body| {
                body.lines().rev().find_map(|l| {
                    let (path, rest) = l.split_once(".py:")?;
                    let number: u32 = rest.split(':').next()?.trim().parse().ok()?;
                    Some((PathBuf::from(format!("{}.py", path.trim())), number))
                })
            });
        results.push(TestResult {
            name,
            outcome,
            message,
            location,
        });
    }
    Ok(results)
}

// ---- debugging ----------------------------------------------------------------------------

/// The `src` folder above `program` when it belongs to a `src`-layout
/// project (`src` next to `pyproject.toml`, `setup.py` or `setup.cfg`) and
/// sits in a package below it.
fn src_layout_root(program: &Path) -> Option<PathBuf> {
    let src = program
        .ancestors()
        .skip(2)
        .take(8)
        .find(|dir| dir.file_name().is_some_and(|n| n == "src"))?;
    let project = src.parent()?;
    ["pyproject.toml", "setup.py", "setup.cfg"]
        .iter()
        .any(|m| project.join(m).is_file())
        .then(|| src.to_path_buf())
}

#[derive(Debug)]
pub(crate) struct PythonDebug {
    id: ProviderId,
}

impl PythonDebug {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.python/debugpy"),
        }
    }
}

impl LanguageProvider for PythonDebug {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Debug]
    }
    /// debugpy's adapter speaking DAP over stdio (`python -m
    /// debugpy.adapter`), run by the selected interpreter. The adapter
    /// talks to the program it starts over a loopback connection only.
    fn debug_plan(&self, config: &DebugConfig) -> Result<LaunchPlan, ProviderError> {
        let DebugRequest::Launch { program, .. } = &config.request else {
            return Err(ProviderError::Invalid(
                "attaching to a running Python process is not supported yet".into(),
            ));
        };
        let script = program
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("py"));
        if !program.is_absolute() || !program.is_file() || !script {
            return Err(ProviderError::Invalid(format!(
                "{} is not a Python file",
                program.display()
            )));
        }
        let interpreter = config
            .toolchain
            .clone()
            .or_else(|| find_on_path(default_python(), std::env::var_os("PATH").as_deref()))
            .ok_or_else(|| {
                ProviderError::Failed("no Python interpreter is selected or on PATH".into())
            })?;
        if let Some(venv) = venv_of(&interpreter)
            && venv_has(&venv, "debugpy") == Some(false)
        {
            return Err(ProviderError::Failed(
                "debugpy is not installed in the selected environment. Install it yourself (`python -m pip install debugpy`); Sorite never installs packages.".into(),
            ));
        }
        let cwd = program.parent().map(Path::to_path_buf).unwrap_or_default();
        let DebugRequest::Launch { args, .. } = &config.request else {
            unreachable!("attach was refused above")
        };
        // debugpy's documented launch configuration: output comes back as
        // protocol events, and only the user's code is stepped into.
        let mut arguments = json!({
            "name": config.name,
            "type": "debugpy",
            "request": "launch",
            "program": program,
            "args": args,
            "cwd": cwd,
            "python": [interpreter.clone()],
            "console": "internalConsole",
            "redirectOutput": true,
            "justMyCode": true,
            "showReturnValue": false,
        });
        // A module of a `src`-layout package imports the package as tasks
        // run it: with `src` on the import path.
        if let Some(src) = src_layout_root(program) {
            let mut path = src.to_string_lossy().into_owned();
            if let Some(existing) = std::env::var_os("PYTHONPATH").filter(|p| !p.is_empty()) {
                path.push(if cfg!(windows) { ';' } else { ':' });
                path.push_str(&existing.to_string_lossy());
            }
            arguments["env"] = json!({ "PYTHONPATH": path });
        }
        Ok(LaunchPlan {
            adapter: Invocation {
                program: interpreter,
                args: vec!["-m".into(), "debugpy.adapter".into()],
                cwd: cwd.clone(),
                env: BTreeMap::new(),
            },
            adapter_id: "debugpy".into(),
            request: config.request.clone(),
            arguments,
            cwd,
            // debugpy shows values with repr(), which can run program code.
            locals_without_side_effects: false,
        })
    }
}

#[cfg(test)]
mod tests;
