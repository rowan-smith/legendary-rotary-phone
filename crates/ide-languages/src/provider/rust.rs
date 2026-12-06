//! Rust providers: Cargo projects, toolchain, Cargo tasks with JSON
//! diagnostics and test results, and the debug launch plan.
//!
//! Discovery is static: `Cargo.toml` files from the bounded snapshot,
//! read as TOML (at most 256 KiB each), plus Cargo's conventional target
//! files. Cargo is never run to discover anything; it runs only as a task
//! the user starts in a trusted folder.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::bundled::{find_versioned_on_path, read_small_toml};
use super::{
    BuildArtifact, CancelToken, DebugConfig, DebugRequest, Invocation, LanguageProvider,
    LaunchPlan, OutputParser, OutputStream, ParsedItem, ProjectDescriptor, ProjectTarget,
    ProviderError, ProviderId, ProviderRole, RootMarker, TargetKind, TaskAction, TaskDescriptor,
    TaskDiagnostic, TaskPlan, TaskSeverity, TestOutcome, TestResult, ToolchainRequest,
    ToolchainStatus, WorkspaceSnapshot, find_on_path,
};
use crate::language::LanguageId;

/// Tasks offered per project at most.
const MAX_TASKS: usize = 200;
/// Entries read from one conventional target folder (`src/bin`, `tests`, ...).
const MAX_TARGET_FILES: usize = 500;

fn id(text: &str) -> ProviderId {
    ProviderId::parse(text).expect("bundled provider ids are valid")
}

// ---- static Cargo model -------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoPackage {
    pub name: String,
    /// Folder relative to the snapshot root (`""` for the root).
    pub dir: String,
    pub targets: Vec<ProjectTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoWorkspace {
    pub dir: String,
    pub packages: Vec<CargoPackage>,
}

fn join(dir: &str, rest: &str) -> String {
    if dir.is_empty() {
        rest.to_owned()
    } else {
        format!("{dir}/{rest}")
    }
}

/// `rel` (a folder relative to a workspace root) matches a `members`
/// pattern: `*` matches one path component, other components literally.
fn member_matches(pattern: &str, rel: &str) -> bool {
    let pattern = pattern.trim_end_matches('/');
    let p: Vec<&str> = pattern.split('/').filter(|c| *c != ".").collect();
    let r: Vec<&str> = rel.split('/').collect();
    p.len() == r.len()
        && p.iter().zip(&r).all(|(p, r)| {
            *p == "*"
                || *p == *r
                || p.split_once('*').is_some_and(|(a, b)| {
                    r.starts_with(a) && r.ends_with(b) && r.len() >= a.len() + b.len()
                })
        })
}

fn strings(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(toml::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn named_targets(table: &toml::Table, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(toml::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|t| t.get("name")?.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn auto(table: &toml::Table, key: &str) -> bool {
    table
        .get("package")
        .and_then(|p| p.get(key))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true)
}

/// Targets of a package, from its manifest and Cargo's conventional files.
fn package_targets(
    root: &Path,
    name: &str,
    dir: &str,
    table: &toml::Table,
    files: &HashSet<&str>,
) -> Vec<ProjectTarget> {
    let has = |rel: &str| files.contains(join(dir, rel).as_str());
    // Conventional target folders are listed from disk, one level (plus
    // `<name>/main.rs`), because the discovery snapshot skips folders
    // named `bin` and stops at a fixed depth.
    let prefixed = |folder: &str| -> Vec<String> {
        let base = root.join(join(dir, folder));
        let Ok(read) = std::fs::read_dir(&base) else {
            return Vec::new();
        };
        let mut names: Vec<String> = read
            .flatten()
            .take(MAX_TARGET_FILES)
            .filter_map(|entry| {
                let file_type = entry.file_type().ok()?;
                let file = entry.file_name().into_string().ok()?;
                if file_type.is_file() {
                    file.strip_suffix(".rs").map(str::to_owned)
                } else if file_type.is_dir() && entry.path().join("main.rs").is_file() {
                    Some(file)
                } else {
                    None
                }
            })
            .collect();
        names.sort();
        names
    };
    let mut set: BTreeSet<(TargetKind, String)> = BTreeSet::new();
    let lib_name = table
        .get("lib")
        .and_then(|l| l.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned);
    if lib_name.is_some() || has("src/lib.rs") {
        set.insert((
            TargetKind::Library,
            lib_name.unwrap_or_else(|| name.replace('-', "_")),
        ));
    }
    for bin in named_targets(table, "bin") {
        set.insert((TargetKind::Binary, bin));
    }
    if auto(table, "autobins") {
        if has("src/main.rs") {
            set.insert((TargetKind::Binary, name.to_owned()));
        }
        for bin in prefixed("src/bin") {
            set.insert((TargetKind::Binary, bin));
        }
    }
    for test in named_targets(table, "test") {
        set.insert((TargetKind::Test, test));
    }
    if auto(table, "autotests") {
        for test in prefixed("tests") {
            set.insert((TargetKind::Test, test));
        }
    }
    for example in named_targets(table, "example") {
        set.insert((TargetKind::Example, example));
    }
    if auto(table, "autoexamples") {
        for example in prefixed("examples") {
            set.insert((TargetKind::Example, example));
        }
    }
    set.into_iter()
        .map(|(kind, target)| ProjectTarget {
            name: target,
            kind,
            package: Some(name.to_owned()),
            ..Default::default()
        })
        .collect()
}

/// Group the snapshot's Cargo manifests into workspaces (a standalone
/// package is a workspace of one).
pub(crate) fn cargo_model(
    snapshot: &WorkspaceSnapshot,
    cancel: &CancelToken,
) -> Result<Vec<CargoWorkspace>, ProviderError> {
    let files: HashSet<&str> = snapshot
        .files()
        .filter(|e| !e.is_dir)
        .map(|e| e.path.as_str())
        .collect();
    let mut roots: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
    let mut packages: Vec<CargoPackage> = Vec::new();
    for entry in snapshot.files() {
        cancel.check()?;
        if entry.is_dir || entry.file_name() != "Cargo.toml" {
            continue;
        }
        let Some(table) = read_small_toml(&snapshot.absolute(&entry.path)) else {
            continue;
        };
        let dir = entry.folder().to_owned();
        if let Some(workspace) = table.get("workspace") {
            roots.push((
                dir.clone(),
                strings(workspace.get("members")),
                strings(workspace.get("exclude")),
            ));
        }
        if let Some(name) = table
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
        {
            packages.push(CargoPackage {
                name: name.to_owned(),
                targets: package_targets(&snapshot.root, name, &dir, &table, &files),
                dir,
            });
        }
    }
    // Deepest workspace first, so a nested workspace keeps its members.
    roots.sort_by_key(|(dir, ..)| {
        std::cmp::Reverse(dir.matches('/').count() + usize::from(!dir.is_empty()))
    });
    let mut workspaces: BTreeMap<String, Vec<CargoPackage>> = BTreeMap::new();
    for package in packages {
        let owner = roots.iter().find(|(root, members, exclude)| {
            if package.dir == *root {
                return true;
            }
            let Some(rel) = (if root.is_empty() {
                Some(package.dir.as_str())
            } else {
                package.dir.strip_prefix(&format!("{root}/"))
            }) else {
                return false;
            };
            members.iter().any(|m| member_matches(m, rel))
                && !exclude.iter().any(|e| member_matches(e, rel))
        });
        let dir = owner.map_or_else(|| package.dir.clone(), |(root, ..)| root.clone());
        workspaces.entry(dir).or_default().push(package);
    }
    for (root, ..) in &roots {
        workspaces.entry(root.clone()).or_default();
    }
    Ok(workspaces
        .into_iter()
        .map(|(dir, mut packages)| {
            packages.sort_by(|a, b| a.name.cmp(&b.name));
            CargoWorkspace { dir, packages }
        })
        .collect())
}

// ---- project provider ------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct CargoProjects {
    id: ProviderId,
}

impl CargoProjects {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.rust/project"),
        }
    }
}

const RUST_MARKERS: &[RootMarker] = &[RootMarker::File("Cargo.toml")];

impl LanguageProvider for CargoProjects {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Project]
    }
    fn root_markers(&self) -> &[RootMarker] {
        RUST_MARKERS
    }
    fn discover_projects(
        &self,
        snapshot: &WorkspaceSnapshot,
        cancel: &CancelToken,
    ) -> Result<Vec<ProjectDescriptor>, ProviderError> {
        Ok(cargo_model(snapshot, cancel)?
            .into_iter()
            .map(|w| ProjectDescriptor {
                id: format!(
                    "{}#{}",
                    self.id,
                    if w.dir.is_empty() { "." } else { &w.dir }
                ),
                provider: self.id.clone(),
                root: snapshot.absolute(&w.dir),
                language: LanguageId::new("rust"),
                toolchain: None,
                targets: w.packages.into_iter().flat_map(|p| p.targets).collect(),
            })
            .collect())
    }
}

// ---- toolchain ----------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct RustToolchain {
    id: ProviderId,
}

impl RustToolchain {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.rust/toolchain"),
        }
    }
}

/// The toolchain a project selects with `rust-toolchain.toml` (or the
/// legacy `rust-toolchain` file), read without running rustup.
pub(crate) fn selected_toolchain(root: &Path) -> Option<String> {
    for dir in root.ancestors().take(8) {
        if let Some(table) = read_small_toml(&dir.join("rust-toolchain.toml")) {
            return table
                .get("toolchain")
                .and_then(|t| t.get("channel"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned);
        }
        let legacy = dir.join("rust-toolchain");
        if let Ok(meta) = std::fs::symlink_metadata(&legacy)
            && meta.is_file()
            && meta.len() < 4096
        {
            let text = std::fs::read_to_string(&legacy).ok()?;
            if let Ok(table) = text.parse::<toml::Table>() {
                return table
                    .get("toolchain")
                    .and_then(|t| t.get("channel"))
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned);
            }
            return text
                .lines()
                .next()
                .map(|l| l.trim().to_owned())
                .filter(|l| !l.is_empty());
        }
    }
    None
}

impl LanguageProvider for RustToolchain {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Toolchain]
    }
    fn discover_toolchain(
        &self,
        request: &ToolchainRequest,
        cancel: &CancelToken,
    ) -> Result<ToolchainStatus, ProviderError> {
        cancel.check()?;
        let selected = request
            .project
            .as_ref()
            .and_then(|p| selected_toolchain(&p.root));
        match find_on_path("cargo", request.path_var.as_deref()) {
            Some(path) => Ok(ToolchainStatus::Found {
                name: "cargo".into(),
                path,
                version: selected.map(|c| format!("{c} (selected by rust-toolchain)")),
            }),
            None => Ok(ToolchainStatus::Missing {
                name: "cargo".into(),
                guidance: match selected {
                    Some(channel) => format!(
                        "This project selects Rust {channel}. Install it with rustup (https://rustup.rs): `rustup toolchain install {channel}`. Sorite never installs toolchains."
                    ),
                    None => "Install Rust with rustup (https://rustup.rs), then reopen the workspace. Sorite never installs toolchains.".into(),
                },
            }),
        }
    }
}

/// A failed test's message and location, from libtest's failure report.
type FailureDetail = (Option<String>, Option<(PathBuf, u32)>);

// ---- tasks -----------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct CargoTasks {
    id: ProviderId,
}

impl CargoTasks {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.rust/cargo"),
        }
    }
}

/// Environment for Cargo tasks: never let rustup download a toolchain the
/// project selects, and keep output free of colour codes.
fn cargo_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("RUSTUP_AUTO_INSTALL".to_owned(), "0".to_owned()),
        ("CARGO_TERM_COLOR".to_owned(), "never".to_owned()),
    ])
}

/// The Cargo arguments for a task id. Ids: `build`, `check`, `test`,
/// `restore`, `build:<pkg>`, `test:<pkg>`, `run:<pkg>/<bin>`,
/// `test:<pkg>/<test>`.
fn cargo_args(task: &str) -> Option<Vec<String>> {
    let json = "--message-format=json".to_owned();
    let s = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    Some(match task {
        "build" => [s(&["build", "--workspace"]), vec![json]].concat(),
        "check" => [s(&["check", "--workspace", "--all-targets"]), vec![json]].concat(),
        "test" => [s(&["test", "--workspace"]), vec![json]].concat(),
        "restore" => s(&["fetch"]),
        _ => {
            let (kind, rest) = task.split_once(':')?;
            match (kind, rest.split_once('/')) {
                ("build", None) => [s(&["build", "-p", rest]), vec![json]].concat(),
                ("test", None) => [s(&["test", "-p", rest]), vec![json]].concat(),
                ("run", Some((pkg, bin))) => {
                    [s(&["run", "-p", pkg, "--bin", bin]), vec![json]].concat()
                }
                ("test", Some((pkg, test))) => {
                    [s(&["test", "-p", pkg, "--test", test]), vec![json]].concat()
                }
                _ => return None,
            }
        }
    })
}

impl LanguageProvider for CargoTasks {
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
        let mut tasks = vec![
            task(
                "build".into(),
                "cargo build".into(),
                None,
                TaskAction::Build,
            ),
            task(
                "check".into(),
                "cargo check".into(),
                None,
                TaskAction::Check,
            ),
            task("test".into(), "cargo test".into(), None, TaskAction::Test),
            task(
                "restore".into(),
                "cargo fetch".into(),
                None,
                TaskAction::Restore,
            ),
        ];
        let packages: BTreeSet<&str> = project
            .targets
            .iter()
            .filter_map(|t| t.package.as_deref())
            .collect();
        for target in &project.targets {
            let Some(pkg) = target.package.as_deref() else {
                continue;
            };
            match target.kind {
                TargetKind::Binary => tasks.push(task(
                    format!("run:{pkg}/{}", target.name),
                    format!("cargo run --bin {}", target.name),
                    Some(format!("{pkg}/{}", target.name)),
                    TaskAction::Run,
                )),
                TargetKind::Test => tasks.push(task(
                    format!("test:{pkg}/{}", target.name),
                    format!("cargo test -p {pkg} --test {}", target.name),
                    Some(format!("{pkg}/{}", target.name)),
                    TaskAction::Test,
                )),
                _ => {}
            }
        }
        if packages.len() > 1 {
            for pkg in packages {
                tasks.push(task(
                    format!("build:{pkg}"),
                    format!("cargo build -p {pkg}"),
                    Some(pkg.to_owned()),
                    TaskAction::Build,
                ));
                tasks.push(task(
                    format!("test:{pkg}"),
                    format!("cargo test -p {pkg}"),
                    Some(pkg.to_owned()),
                    TaskAction::Test,
                ));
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
        let args = cargo_args(&task.id)
            .ok_or_else(|| ProviderError::Invalid(format!("unknown Cargo task `{}`", task.id)))?;
        Ok(TaskPlan {
            invocation: Invocation {
                program: PathBuf::from("cargo"),
                args,
                cwd: project.root.clone(),
                env: cargo_env(),
            },
            parser: Box::new(CargoParser::default()),
        })
    }
}

// ---- output parsing ---------------------------------------------------------------------

/// Reads Cargo's `--message-format=json` lines and libtest's text output.
#[derive(Debug, Default)]
pub struct CargoParser {
    /// Failed tests waiting for their failure section.
    failed: Vec<String>,
    /// Name of the `---- name stdout ----` section being read.
    section: Option<String>,
    /// name → (message, location) from failure sections.
    details: BTreeMap<String, FailureDetail>,
    expect_message: bool,
}

fn severity(level: &str) -> Option<TaskSeverity> {
    Some(match level {
        "error" | "error: internal compiler error" => TaskSeverity::Error,
        "warning" => TaskSeverity::Warning,
        "note" | "help" | "failure-note" => TaskSeverity::Note,
        _ => return None,
    })
}

/// Summary lines rustc adds after the real diagnostics.
fn is_summary(message: &str) -> bool {
    message.starts_with("aborting due to")
        || message.ends_with("warning emitted")
        || message.ends_with("warnings emitted")
        || message.starts_with("For more information about")
}

fn compiler_message(value: &Value) -> Option<ParsedItem> {
    let message = value.get("message")?;
    let level = message.get("level")?.as_str()?;
    let text = message.get("message")?.as_str()?;
    let severity = severity(level)?;
    if is_summary(text) {
        return None;
    }
    let code = message
        .get("code")
        .and_then(|c| c.get("code"))
        .and_then(Value::as_str);
    let text = match code {
        Some(code) => format!("{text} [{code}]"),
        None => text.to_owned(),
    };
    let spans = message.get("spans").and_then(Value::as_array);
    let primary = spans.and_then(|s| {
        s.iter()
            .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
            .or_else(|| s.first())
    });
    let (path, line, column) = match primary {
        Some(span) => (
            PathBuf::from(span.get("file_name")?.as_str()?),
            u32::try_from(span.get("line_start")?.as_u64()?).ok()?,
            span.get("column_start")
                .and_then(Value::as_u64)
                .and_then(|c| u32::try_from(c).ok()),
        ),
        // No location (for example a linker error): listed, not navigable.
        None => (PathBuf::new(), 0, None),
    };
    Some(ParsedItem::Diagnostic(TaskDiagnostic {
        path,
        line,
        column,
        severity,
        message: text,
    }))
}

fn artifact(value: &Value) -> Option<ParsedItem> {
    let executable = value.get("executable")?.as_str()?;
    let target = value.get("target")?;
    Some(ParsedItem::Artifact(BuildArtifact {
        target: target.get("name")?.as_str()?.to_owned(),
        kind: target
            .get("kind")
            .and_then(Value::as_array)
            .and_then(|k| k.first())
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        executable: PathBuf::from(executable),
        test: value
            .get("profile")
            .and_then(|p| p.get("test"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }))
}

/// `thread 'name' panicked at src/lib.rs:10:5:` → path and line.
fn panic_location(line: &str) -> Option<(PathBuf, u32)> {
    let rest = line.split_once("panicked at ")?.1;
    let rest = rest.trim_end_matches(':').trim_end_matches(',');
    // Older toolchains: `panicked at 'msg', src/lib.rs:10:5`.
    let rest = rest.rsplit_once(", ").map_or(rest, |(_, r)| r);
    let mut parts = rest.rsplitn(3, ':');
    let _column = parts.next()?.parse::<u32>().ok()?;
    let line = parts.next()?.parse().ok()?;
    Some((PathBuf::from(parts.next()?), line))
}

impl OutputParser for CargoParser {
    fn line(&mut self, stream: OutputStream, line: &str, out: &mut Vec<ParsedItem>) {
        if stream == OutputStream::Stdout && line.starts_with("{\"reason\":") {
            match serde_json::from_str::<Value>(line) {
                Ok(value) => {
                    let item = match value.get("reason").and_then(Value::as_str) {
                        Some("compiler-message") => compiler_message(&value),
                        Some("compiler-artifact") => artifact(&value),
                        _ => None,
                    };
                    out.extend(item);
                }
                Err(_) => out.push(ParsedItem::Malformed(line.chars().take(200).collect())),
            }
            return;
        }
        // libtest's human output.
        if let Some(rest) = line.strip_prefix("test ")
            && let Some((name, result)) = rest.rsplit_once(" ... ")
        {
            let name = name.to_owned();
            match result.trim() {
                "ok" => out.push(ParsedItem::Test(TestResult {
                    name,
                    outcome: TestOutcome::Passed,
                    message: None,
                    location: None,
                })),
                "FAILED" => self.failed.push(name),
                other if other.starts_with("ignored") => out.push(ParsedItem::Test(TestResult {
                    name,
                    outcome: TestOutcome::Skipped,
                    message: other.strip_prefix("ignored, ").map(str::to_owned),
                    location: None,
                })),
                _ => {}
            }
            return;
        }
        if let Some(name) = line
            .strip_prefix("---- ")
            .and_then(|l| l.strip_suffix(" stdout ----"))
        {
            self.section = Some(name.to_owned());
            self.expect_message = false;
            return;
        }
        if line == "failures:" || line.starts_with("test result:") {
            self.section = None;
            return;
        }
        if let Some(name) = &self.section {
            let entry = self.details.entry(name.clone()).or_default();
            if self.expect_message {
                if entry.0.is_none() && !line.trim().is_empty() {
                    entry.0 = Some(line.trim().chars().take(500).collect());
                }
                self.expect_message = false;
            } else if line.contains("panicked at ") {
                entry.1 = panic_location(line);
                // Newer toolchains put the message on the next line.
                self.expect_message = line.ends_with(':');
                if let Some((_, msg)) = line.split_once("panicked at '") {
                    entry.0 = msg.rsplit_once("', ").map(|(m, _)| m.to_owned());
                }
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<ParsedItem>) {
        for name in self.failed.drain(..) {
            let (message, location) = self.details.remove(&name).unwrap_or_default();
            out.push(ParsedItem::Test(TestResult {
                name,
                outcome: TestOutcome::Failed,
                message,
                location,
            }));
        }
    }
}

// ---- debugging ---------------------------------------------------------------------------

/// Launch plans for `lldb-dap` (LLVM's Debug Adapter Protocol server). The
/// program must be an artifact a build reported; nothing is guessed.
#[derive(Debug)]
pub(crate) struct RustDebug {
    id: ProviderId,
}

impl RustDebug {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.rust/lldb-dap"),
        }
    }
}

/// Adapter names tried on `PATH` (newest name first; `lldb-vscode` was
/// renamed `lldb-dap` in LLVM 18).
const LLDB_DAP: &[&str] = &["lldb-dap", "lldb-vscode"];

impl LanguageProvider for RustDebug {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Debug]
    }
    fn debug_plan(&self, config: &DebugConfig) -> Result<LaunchPlan, ProviderError> {
        let path_var = std::env::var_os("PATH");
        let adapter = LLDB_DAP
            .iter()
            .find_map(|name| find_on_path(name, path_var.as_deref()))
            .or_else(|| find_versioned_on_path("lldb-dap", path_var.as_deref()))
            .ok_or_else(|| {
                ProviderError::Failed(
                    "lldb-dap was not found on PATH. Install LLDB (LLVM 18 or newer) from your system packages or https://releases.llvm.org; Sorite does not download it.".into(),
                )
            })?;
        let cwd = match &config.request {
            DebugRequest::Launch { program, .. } => {
                if !program.is_absolute() || !program.is_file() {
                    return Err(ProviderError::Invalid(format!(
                        "{} is not a built executable; build the target first",
                        program.display()
                    )));
                }
                program.parent().map(Path::to_path_buf).unwrap_or_default()
            }
            DebugRequest::Attach { .. } => PathBuf::new(),
        };
        // lldb-dap's documented launch arguments; the program's output
        // comes back as protocol events.
        let arguments = match &config.request {
            DebugRequest::Launch { program, args } => serde_json::json!({
                "name": config.name,
                "program": program,
                "args": args,
                "cwd": cwd,
                "stopOnEntry": false,
            }),
            DebugRequest::Attach { process_id } => serde_json::json!({ "pid": process_id }),
        };
        Ok(LaunchPlan {
            adapter: Invocation {
                program: adapter,
                args: Vec::new(),
                cwd: cwd.clone(),
                env: BTreeMap::new(),
            },
            adapter_id: "lldb-dap".into(),
            arguments,
            request: config.request.clone(),
            cwd,
            // lldb-dap reads locals from memory and debug information; its
            // formatters run in the debugger, never in the program.
            locals_without_side_effects: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::SnapshotLimits;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn members_group_packages_and_targets_follow_cargo_conventions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"app\"]\nexclude = [\"crates/skip\"]\n",
        );
        write(
            root,
            "crates/core/Cargo.toml",
            "[package]\nname = \"my-core\"\n",
        );
        write(root, "crates/core/src/lib.rs", "");
        write(root, "crates/core/tests/smoke.rs", "");
        write(root, "crates/core/tests/multi/main.rs", "");
        write(
            root,
            "crates/skip/Cargo.toml",
            "[package]\nname = \"skip\"\n",
        );
        write(
            root,
            "app/Cargo.toml",
            "[package]\nname = \"app\"\n[[bin]]\nname = \"tool\"\npath = \"src/tool.rs\"\n",
        );
        write(root, "app/src/main.rs", "");
        write(root, "app/src/bin/extra.rs", "");
        write(root, "app/examples/demo.rs", "");
        write(
            root,
            "other/Cargo.toml",
            "[package]\nname = \"loose\"\nautobins = false\n",
        );
        write(root, "other/src/main.rs", "");
        let cancel = CancelToken::new();
        let snapshot = WorkspaceSnapshot::scan(root, &SnapshotLimits::default(), &cancel).unwrap();
        let model = cargo_model(&snapshot, &cancel).unwrap();
        let shape: Vec<(String, Vec<String>)> = model
            .iter()
            .map(|w| {
                (
                    w.dir.clone(),
                    w.packages.iter().map(|p| p.name.clone()).collect(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("".into(), vec!["app".into(), "my-core".into()]),
                ("crates/skip".into(), vec!["skip".into()]),
                ("other".into(), vec!["loose".into()]),
            ]
        );
        let targets = |pkg: &str| -> Vec<(TargetKind, String)> {
            model
                .iter()
                .flat_map(|w| &w.packages)
                .find(|p| p.name == pkg)
                .unwrap()
                .targets
                .iter()
                .map(|t| (t.kind, t.name.clone()))
                .collect()
        };
        assert_eq!(
            targets("my-core"),
            [
                (TargetKind::Library, "my_core".into()),
                (TargetKind::Test, "multi".into()),
                (TargetKind::Test, "smoke".into()),
            ]
        );
        assert_eq!(
            targets("app"),
            [
                (TargetKind::Binary, "app".into()),
                (TargetKind::Binary, "extra".into()),
                (TargetKind::Binary, "tool".into()),
                (TargetKind::Example, "demo".into()),
            ]
        );
        assert!(targets("loose").is_empty(), "autobins = false");

        let project = CargoProjects::new()
            .discover_projects(&snapshot, &cancel)
            .unwrap();
        let tasks = CargoTasks::new().tasks(&project[0]).unwrap();
        let ids: Vec<_> = tasks.iter().map(|t| t.id.as_str()).collect();
        assert!(ids.contains(&"run:app/tool"), "{ids:?}");
        assert!(ids.contains(&"test:my-core/smoke"), "{ids:?}");
        assert!(ids.contains(&"build:my-core"), "{ids:?}");
        let plan = CargoTasks::new()
            .resolve_task(
                &project[0],
                &tasks
                    .iter()
                    .find(|t| t.id == "run:app/tool")
                    .unwrap()
                    .clone(),
            )
            .unwrap();
        assert_eq!(
            plan.invocation.args,
            ["run", "-p", "app", "--bin", "tool", "--message-format=json"]
        );
        assert_eq!(
            plan.invocation
                .env
                .get("RUSTUP_AUTO_INSTALL")
                .map(String::as_str),
            Some("0")
        );
        assert!(cargo_args("run:../../x").is_none() || cargo_args("bogus").is_none());
    }

    #[test]
    fn member_patterns() {
        assert!(member_matches("crates/*", "crates/a"));
        assert!(!member_matches("crates/*", "crates/a/b"));
        assert!(member_matches("./app/", "app"));
        assert!(member_matches("lib-*", "lib-x"));
        assert!(!member_matches("lib-*", "bin-x"));
    }

    #[test]
    fn toolchain_selection_is_read_not_run() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.80.0\"\n",
        );
        write(dir.path(), "a/b/x", "");
        assert_eq!(
            selected_toolchain(&dir.path().join("a/b")).as_deref(),
            Some("1.80.0")
        );
        let legacy = tempfile::tempdir().unwrap();
        write(legacy.path(), "rust-toolchain", "nightly-2024-01-01\n");
        assert_eq!(
            selected_toolchain(legacy.path()).as_deref(),
            Some("nightly-2024-01-01")
        );
        let status = RustToolchain::new()
            .discover_toolchain(
                &ToolchainRequest {
                    project: Some(ProjectDescriptor {
                        id: "x".into(),
                        provider: id("axiom.rust/project"),
                        root: dir.path().to_path_buf(),
                        language: LanguageId::new("rust"),
                        toolchain: None,
                        targets: Vec::new(),
                    }),
                    path_var: Some("".into()),
                },
                &CancelToken::new(),
            )
            .unwrap();
        let ToolchainStatus::Missing { guidance, .. } = status else {
            panic!()
        };
        assert!(
            guidance.contains("rustup toolchain install 1.80.0"),
            "{guidance}"
        );
    }

    fn parse(lines: &[&str]) -> Vec<ParsedItem> {
        let mut parser = CargoParser::default();
        let mut out = Vec::new();
        for line in lines {
            parser.line(OutputStream::Stdout, line, &mut out);
        }
        parser.finish(&mut out);
        out
    }

    #[test]
    fn cargo_json_and_libtest_output_become_results() {
        let error = r#"{"reason":"compiler-message","package_id":"x","manifest_path":"/w/Cargo.toml","target":{"kind":["bin"],"name":"demo"},"message":{"rendered":"...","message":"mismatched types","code":{"code":"E0308","explanation":null},"level":"error","spans":[{"file_name":"src/main.rs","byte_start":1,"byte_end":2,"line_start":4,"line_end":4,"column_start":21,"column_end":22,"is_primary":true,"text":[],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[]}}"#;
        let summary = r#"{"reason":"compiler-message","package_id":"x","manifest_path":"/w/Cargo.toml","target":{"kind":["bin"],"name":"demo"},"message":{"rendered":"","message":"aborting due to 1 previous error","code":null,"level":"error","spans":[],"children":[]}}"#;
        let linker = r#"{"reason":"compiler-message","package_id":"x","manifest_path":"/w/Cargo.toml","target":{"kind":["bin"],"name":"demo"},"message":{"rendered":"","message":"linking with `cc` failed","code":null,"level":"error","spans":[],"children":[]}}"#;
        let artifact = r#"{"reason":"compiler-artifact","package_id":"x","manifest_path":"/w/Cargo.toml","target":{"kind":["bin"],"crate_types":["bin"],"name":"demo","src_path":"/w/src/main.rs"},"profile":{"opt_level":"0","test":false},"features":[],"filenames":["/w/target/debug/demo"],"executable":"/w/target/debug/demo","fresh":false}"#;
        let items = parse(&[
            error,
            summary,
            linker,
            artifact,
            r#"{"reason":"build-finished","success":false}"#,
            r#"{"reason":"compiler-message", broken"#,
            "{not cargo json from the program}",
            "running 3 tests",
            "test tests::adds ... ok",
            "test tests::divides ... FAILED",
            "test tests::later ... ignored, not ready",
            "",
            "failures:",
            "",
            "---- tests::divides stdout ----",
            "",
            "thread 'tests::divides' panicked at src/lib.rs:12:9:",
            "assertion `left == right` failed",
            "",
            "failures:",
            "    tests::divides",
            "test result: FAILED. 1 passed; 1 failed; 1 ignored",
        ]);
        let ParsedItem::Diagnostic(d) = &items[0] else {
            panic!("{items:?}")
        };
        assert_eq!(
            (
                d.path.to_str().unwrap(),
                d.line,
                d.column,
                d.severity,
                d.message.as_str()
            ),
            (
                "src/main.rs",
                4,
                Some(21),
                TaskSeverity::Error,
                "mismatched types [E0308]"
            )
        );
        let ParsedItem::Diagnostic(d) = &items[1] else {
            panic!("{items:?}")
        };
        assert_eq!(
            (d.line, d.message.as_str()),
            (0, "linking with `cc` failed")
        );
        assert!(
            matches!(&items[2], ParsedItem::Artifact(a) if a.executable == Path::new("/w/target/debug/demo") && !a.test)
        );
        assert!(matches!(&items[3], ParsedItem::Malformed(_)));
        let tests: Vec<_> = items[4..]
            .iter()
            .map(|i| match i {
                ParsedItem::Test(t) => (
                    t.name.as_str(),
                    t.outcome,
                    t.message.clone(),
                    t.location.clone(),
                ),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            tests,
            [
                ("tests::adds", TestOutcome::Passed, None, None),
                (
                    "tests::later",
                    TestOutcome::Skipped,
                    Some("not ready".into()),
                    None
                ),
                (
                    "tests::divides",
                    TestOutcome::Failed,
                    Some("assertion `left == right` failed".into()),
                    Some((PathBuf::from("src/lib.rs"), 12))
                ),
            ]
        );
    }

    #[test]
    fn debug_plans_need_a_real_artifact() {
        let plan = RustDebug::new().debug_plan(&DebugConfig {
            toolchain: None,
            name: "x".into(),
            project: None,
            request: DebugRequest::Launch {
                program: PathBuf::from("target/debug/guessed"),
                args: Vec::new(),
            },
        });
        // Either lldb-dap is missing (most machines) or the path is refused.
        assert!(plan.is_err());
    }
}
