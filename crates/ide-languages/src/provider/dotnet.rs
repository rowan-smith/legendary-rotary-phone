//! .NET providers: solutions and C# projects, SDK selection, `dotnet` tasks
//! with MSBuild diagnostics and TRX test results, and the debug launch plan.
//!
//! Discovery is static. `.sln` files are read as text; `.slnx`, `.csproj`
//! and TRX files are read as XML with DTDs refused, so no external entity is
//! ever resolved. MSBuild is never evaluated: a property that depends on a
//! condition or another property is reported as unresolved, not guessed.
//! The SDK list comes from the `sdk` folder next to the `dotnet` host, which
//! is what `dotnet --list-sdks` prints, without running anything.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    BuildArtifact, CancelToken, DebugConfig, DebugRequest, Invocation, LanguageProvider,
    LaunchPlan, OutputParser, OutputStream, ParsedItem, ProjectDescriptor, ProjectTarget,
    ProviderError, ProviderId, ProviderRole, RootMarker, TargetKind, TaskAction, TaskDescriptor,
    TaskDiagnostic, TaskPlan, TaskSeverity, TestOutcome, TestResult, ToolchainRequest,
    ToolchainStatus, WorkspaceSnapshot, find_on_path,
};
use crate::language::LanguageId;

/// Largest solution or project file read.
const MAX_PROJECT_FILE: u64 = 1024 * 1024;
/// Largest `global.json` read.
const MAX_GLOBAL_JSON: u64 = 64 * 1024;
/// Largest TRX file read, and how many are read per run.
const MAX_TRX: u64 = 16 * 1024 * 1024;
const MAX_TRX_FILES: usize = 64;
/// XML nodes parsed per file.
const MAX_XML_NODES: u32 = 200_000;
/// SDK folders listed.
const MAX_SDKS: usize = 200;
/// Tasks offered per project at most.
const MAX_TASKS: usize = 200;

fn id(text: &str) -> ProviderId {
    ProviderId::parse(text).expect("bundled provider ids are valid")
}

fn read_small(path: &Path, max: u64) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// XML without DTDs (so without external entities) and with a node limit.
fn parse_xml(text: &str) -> Result<roxmltree::Document<'_>, String> {
    let options = roxmltree::ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_XML_NODES,
        // No resolver: an external entity is never loaded.
        entity_resolver: None,
    };
    roxmltree::Document::parse_with_options(text, options).map_err(|e| e.to_string())
}

/// `dir` + a Windows- or Unix-style relative path, normalised without
/// touching the disk. `None` when it leaves the snapshot root.
fn join_relative(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in rel.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn folder_of(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn stem(rel: &str) -> &str {
    let file = rel.rsplit('/').next().unwrap_or(rel);
    file.rsplit_once('.').map_or(file, |(stem, _)| stem)
}

// ---- static model ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CsProject {
    /// Project file relative to the snapshot root.
    pub path: String,
    pub name: String,
    pub kind: TargetKind,
    pub frameworks: Vec<String>,
    /// Referenced project files, relative to the snapshot root.
    pub references: Vec<String>,
    pub unresolved: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Solution {
    pub path: String,
    /// Project files it lists, relative to the snapshot root.
    pub projects: Vec<String>,
    pub unresolved: Vec<String>,
}

/// Read a project file's statically known facts.
pub(crate) fn read_csproj(root: &Path, rel: &str, has_build_props: bool) -> CsProject {
    let mut project = CsProject {
        path: rel.to_owned(),
        name: stem(rel).to_owned(),
        kind: TargetKind::Library,
        frameworks: Vec::new(),
        references: Vec::new(),
        unresolved: Vec::new(),
    };
    if has_build_props {
        project
            .unresolved
            .push("Directory.Build.props can change these properties".into());
    }
    let Some(text) = read_small(&root.join(rel), MAX_PROJECT_FILE) else {
        project
            .unresolved
            .push("the project file could not be read (missing, linked or too large)".into());
        return project;
    };
    let doc = match parse_xml(&text) {
        Ok(doc) => doc,
        Err(err) => {
            project.unresolved.push(format!("not valid XML: {err}"));
            return project;
        }
    };
    let root_el = doc.root_element();
    let sdk = root_el.attribute("Sdk").unwrap_or_default();
    let mut output_type: Option<String> = None;
    if sdk.contains("Sdk.Web") || sdk.contains("Sdk.Worker") || sdk.contains("Sdk.Razor") {
        output_type = Some("Exe".into());
    }
    let mut is_test = false;
    let dir = folder_of(rel);
    for node in root_el.descendants().filter(|n| n.is_element()) {
        let name = node.tag_name().name();
        let conditional = node.has_attribute("Condition")
            || node
                .parent_element()
                .is_some_and(|p| p.has_attribute("Condition"));
        match name {
            "TargetFramework" | "TargetFrameworks" | "OutputType" | "AssemblyName"
            | "IsTestProject" => {
                let value = node.text().unwrap_or_default().trim().to_owned();
                if conditional || value.contains("$(") {
                    project
                        .unresolved
                        .push(format!("{name} depends on a condition or another property"));
                    continue;
                }
                match name {
                    "TargetFramework" | "TargetFrameworks" => {
                        project.frameworks = value
                            .split(';')
                            .map(str::trim)
                            .filter(|f| !f.is_empty())
                            .map(str::to_owned)
                            .collect();
                    }
                    "OutputType" => output_type = Some(value),
                    "AssemblyName" if !value.is_empty() => project.name = value,
                    "IsTestProject" => is_test = value.eq_ignore_ascii_case("true"),
                    _ => {}
                }
            }
            "PackageReference" => {
                if node
                    .attribute("Include")
                    .is_some_and(|p| p.eq_ignore_ascii_case("Microsoft.NET.Test.Sdk"))
                {
                    is_test = true;
                }
            }
            "ProjectReference" => {
                let Some(include) = node.attribute("Include") else {
                    continue;
                };
                if include.contains("$(") {
                    project
                        .unresolved
                        .push(format!("a project reference uses a property: {include}"));
                    continue;
                }
                match join_relative(dir, include) {
                    Some(path) => project.references.push(path),
                    None => project.unresolved.push(format!(
                        "references a project outside the folder: {include}"
                    )),
                }
            }
            _ => {}
        }
    }
    project.kind = if is_test {
        TargetKind::Test
    } else if output_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("Exe") || t.eq_ignore_ascii_case("WinExe"))
    {
        TargetKind::Binary
    } else {
        TargetKind::Library
    };
    project.unresolved.sort();
    project.unresolved.dedup();
    project
}

/// Project paths listed by a solution, relative to the snapshot root.
pub(crate) fn read_solution(root: &Path, rel: &str) -> Solution {
    let mut solution = Solution {
        path: rel.to_owned(),
        projects: Vec::new(),
        unresolved: Vec::new(),
    };
    let Some(text) = read_small(&root.join(rel), MAX_PROJECT_FILE) else {
        solution
            .unresolved
            .push("the solution file could not be read (missing, linked or too large)".into());
        return solution;
    };
    let dir = folder_of(rel);
    let mut listed: Vec<String> = Vec::new();
    if rel.ends_with(".slnx") {
        match parse_xml(&text) {
            Ok(doc) => listed.extend(
                doc.descendants()
                    .filter(|n| n.has_tag_name("Project"))
                    .filter_map(|n| n.attribute("Path"))
                    .map(str::to_owned),
            ),
            Err(err) => solution.unresolved.push(format!("not valid XML: {err}")),
        }
    } else {
        // Project("{type}") = "Name", "path\Name.csproj", "{id}"
        for line in text.lines().map(str::trim_start) {
            let Some(rest) = line.strip_prefix("Project(") else {
                continue;
            };
            let Some((_, values)) = rest.split_once('=') else {
                continue;
            };
            if let Some(path) = values.split(',').nth(1) {
                listed.push(path.trim().trim_matches('"').to_owned());
            }
        }
    }
    for path in listed {
        let lower = path.to_ascii_lowercase();
        if !lower.ends_with(".csproj") {
            // Solution folders and other languages' projects.
            if lower.ends_with("proj") {
                solution
                    .unresolved
                    .push(format!("{path} is not a C# project and is not shown"));
            }
            continue;
        }
        match join_relative(dir, &path) {
            Some(full) if root.join(&full).is_file() => solution.projects.push(full),
            Some(_) => solution
                .unresolved
                .push(format!("lists {path}, which does not exist")),
            None => solution
                .unresolved
                .push(format!("lists {path}, outside the folder")),
        }
    }
    solution.projects.sort();
    solution.projects.dedup();
    solution
}

/// One descriptor per folder that holds solutions; project files no
/// solution lists get the folder they are in.
pub(crate) fn dotnet_model(
    snapshot: &WorkspaceSnapshot,
    cancel: &CancelToken,
) -> Result<Vec<(String, Vec<ProjectTarget>)>, ProviderError> {
    let mut solutions = Vec::new();
    let mut csprojs = Vec::new();
    let mut props_dirs = HashSet::new();
    for entry in snapshot.files() {
        cancel.check()?;
        let name = entry.file_name();
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".sln") || lower.ends_with(".slnx") {
            solutions.push(entry.path.clone());
        } else if lower.ends_with(".csproj") {
            csprojs.push(entry.path.clone());
        } else if name == "Directory.Build.props" {
            props_dirs.insert(entry.folder().to_owned());
        }
    }
    let has_props = |rel: &str| {
        let mut dir = folder_of(rel);
        loop {
            if props_dirs.contains(dir) {
                return true;
            }
            if dir.is_empty() {
                return false;
            }
            dir = folder_of(dir);
        }
    };
    let mut projects: BTreeMap<String, CsProject> = BTreeMap::new();
    for rel in &csprojs {
        cancel.check()?;
        projects.insert(
            rel.clone(),
            read_csproj(&snapshot.root, rel, has_props(rel)),
        );
    }
    let solutions: Vec<Solution> = solutions
        .iter()
        .map(|rel| read_solution(&snapshot.root, rel))
        .collect();

    // folder → (solutions, project files)
    let mut groups: BTreeMap<String, (Vec<&Solution>, BTreeSet<String>)> = BTreeMap::new();
    let mut listed = HashSet::new();
    for solution in &solutions {
        let group = groups
            .entry(folder_of(&solution.path).to_owned())
            .or_default();
        group.0.push(solution);
        for project in &solution.projects {
            group.1.insert(project.clone());
            listed.insert(project.clone());
        }
    }
    for rel in projects.keys().filter(|p| !listed.contains(*p)) {
        groups
            .entry(folder_of(rel).to_owned())
            .or_default()
            .1
            .insert(rel.clone());
    }

    let mut out = Vec::new();
    for (dir, (in_dir, files)) in groups {
        let relative_to = |path: &str| -> String {
            if dir.is_empty() {
                path.to_owned()
            } else {
                path.strip_prefix(&format!("{dir}/"))
                    .map_or_else(|| format!("/{path}"), str::to_owned)
            }
        };
        let mut targets = Vec::new();
        for solution in &in_dir {
            targets.push(ProjectTarget {
                name: stem(&solution.path).to_owned(),
                kind: TargetKind::Solution,
                package: Some(relative_to(&solution.path)),
                references: solution
                    .projects
                    .iter()
                    .map(|p| stem(p).to_owned())
                    .collect(),
                unresolved: solution.unresolved.clone(),
                ..Default::default()
            });
        }
        for file in &files {
            // Listed by a solution but not found in the snapshot: the
            // solution reports it already.
            let Some(project) = projects.get(file) else {
                continue;
            };
            let mut unresolved = project.unresolved.clone();
            if !in_dir.is_empty() && !in_dir.iter().any(|s| s.projects.contains(file)) {
                unresolved.push("not listed in this folder's solution".into());
            }
            targets.push(ProjectTarget {
                name: project.name.clone(),
                kind: project.kind,
                package: Some(relative_to(&project.path)),
                frameworks: project.frameworks.clone(),
                references: project
                    .references
                    .iter()
                    .map(|r| {
                        projects
                            .get(r)
                            .map_or_else(|| stem(r).to_owned(), |p| p.name.clone())
                    })
                    .collect(),
                unresolved,
            });
        }
        out.push((dir, targets));
    }
    Ok(out)
}

// ---- project provider -----------------------------------------------------------

#[derive(Debug)]
pub(crate) struct DotnetProjects {
    id: ProviderId,
}

impl DotnetProjects {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.csharp/project"),
        }
    }
}

const DOTNET_MARKERS: &[RootMarker] = &[
    RootMarker::Suffix(".sln"),
    RootMarker::Suffix(".slnx"),
    RootMarker::Suffix(".csproj"),
];

impl LanguageProvider for DotnetProjects {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Project]
    }
    fn root_markers(&self) -> &[RootMarker] {
        DOTNET_MARKERS
    }
    fn discover_projects(
        &self,
        snapshot: &WorkspaceSnapshot,
        cancel: &CancelToken,
    ) -> Result<Vec<ProjectDescriptor>, ProviderError> {
        Ok(dotnet_model(snapshot, cancel)?
            .into_iter()
            .map(|(dir, targets)| ProjectDescriptor {
                id: format!("{}#{}", self.id, if dir.is_empty() { "." } else { &dir }),
                provider: self.id.clone(),
                root: snapshot.absolute(&dir),
                language: LanguageId::new("csharp"),
                toolchain: None,
                targets,
            })
            .collect())
    }
}

// ---- SDK selection -------------------------------------------------------------------

/// An SDK version: `major.minor.FPP[-pre]`, where F is the feature band.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SdkVersion {
    major: u32,
    minor: u32,
    band: u32,
    patch: u32,
    /// Releases sort after their previews.
    release: bool,
    pre: String,
}

impl SdkVersion {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, pre.to_owned()),
            None => (text, String::new()),
        };
        let mut parts = core.split('.').map(|p| p.parse::<u32>().ok());
        let (major, minor, third) = (parts.next()??, parts.next()??, parts.next()??);
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            band: third / 100,
            patch: third % 100,
            release: pre.is_empty(),
            pre,
        })
    }

    fn line(&self) -> (u32, u32, u32) {
        (self.major, self.minor, self.band)
    }
}

impl std::fmt::Display for SdkVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}.{}.{}",
            self.major,
            self.minor,
            self.band * 100 + self.patch
        )?;
        if !self.release {
            write!(f, "-{}", self.pre)?;
        }
        Ok(())
    }
}

/// What a `global.json` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SdkRequest {
    pub file: PathBuf,
    pub version: Option<String>,
    pub roll_forward: String,
    pub allow_prerelease: bool,
}

/// The nearest `global.json` at or above `dir` (at most 16 levels).
pub(crate) fn global_json(dir: &Path) -> Option<Result<SdkRequest, String>> {
    for folder in dir.ancestors().take(16) {
        let file = folder.join("global.json");
        let Ok(meta) = std::fs::symlink_metadata(&file) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let parsed = read_small(&file, MAX_GLOBAL_JSON)
            .ok_or_else(|| "too large or unreadable".to_owned())
            .and_then(|text| {
                serde_json::from_str::<serde_json::Value>(&text).map_err(|e| e.to_string())
            });
        return Some(match parsed {
            Ok(json) => {
                let sdk = &json["sdk"];
                let version = sdk["version"].as_str().map(str::to_owned);
                Ok(SdkRequest {
                    file,
                    roll_forward: sdk["rollForward"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            if version.is_some() {
                                "latestPatch"
                            } else {
                                "latestMajor"
                            }
                            .into()
                        }),
                    allow_prerelease: sdk["allowPrerelease"].as_bool().unwrap_or(true),
                    version,
                })
            }
            Err(err) => Err(format!("{}: {err}", file.display())),
        });
    }
    None
}

/// The SDK `dotnet` would pick from `installed` for `request`, following
/// the documented `rollForward` policies.
pub(crate) fn select_sdk(
    installed: &[SdkVersion],
    request: Option<&SdkRequest>,
) -> Result<Option<SdkVersion>, String> {
    let allow_pre = request.is_none_or(|r| r.allow_prerelease);
    let usable = installed.iter().filter(|v| allow_pre || v.release);
    let Some(request) = request else {
        return Ok(usable.max().cloned());
    };
    let Some(wanted) = request.version.as_deref() else {
        return Ok(usable.max().cloned());
    };
    let wanted = SdkVersion::parse(wanted)
        .ok_or_else(|| format!("global.json asks for `{wanted}`, which is not an SDK version"))?;
    let at_least: Vec<&SdkVersion> = usable.filter(|v| **v >= wanted).collect();
    // The highest patch of the lowest line that `same` accepts.
    let lowest_line = |same: &dyn Fn(&SdkVersion) -> bool| {
        let line = at_least
            .iter()
            .filter(|v| same(v))
            .map(|v| v.line())
            .min()?;
        at_least
            .iter()
            .filter(|v| v.line() == line)
            .max()
            .map(|v| (*v).clone())
    };
    let highest = |same: &dyn Fn(&SdkVersion) -> bool| {
        at_least
            .iter()
            .filter(|v| same(v))
            .max()
            .map(|v| (*v).clone())
    };
    let band = |v: &SdkVersion| v.line() == wanted.line();
    let minor = |v: &SdkVersion| (v.major, v.minor) == (wanted.major, wanted.minor);
    let major = |v: &SdkVersion| v.major == wanted.major;
    let any = |_: &SdkVersion| true;
    Ok(match request.roll_forward.as_str() {
        "disable" => at_least
            .iter()
            .find(|v| ***v == wanted)
            .map(|v| (*v).clone()),
        "patch" => at_least
            .iter()
            .find(|v| ***v == wanted)
            .map(|v| (*v).clone())
            .or_else(|| highest(&band)),
        "latestPatch" => highest(&band),
        "feature" => lowest_line(&minor),
        "latestFeature" => highest(&minor),
        "minor" => lowest_line(&major),
        "latestMinor" => highest(&major),
        "major" => lowest_line(&any),
        "latestMajor" => highest(&any),
        other => return Err(format!("global.json has an unknown rollForward `{other}`")),
    })
}

/// SDKs next to a `dotnet` host, as `dotnet --list-sdks` reports them.
pub(crate) fn installed_sdks(dotnet: &Path) -> Vec<SdkVersion> {
    let Some(home) = std::fs::canonicalize(dotnet)
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    else {
        return Vec::new();
    };
    let Ok(read) = std::fs::read_dir(home.join("sdk")) else {
        return Vec::new();
    };
    let mut sdks: Vec<SdkVersion> = read
        .flatten()
        .take(MAX_SDKS)
        .filter(|e| e.path().join("dotnet.dll").is_file())
        .filter_map(|e| SdkVersion::parse(&e.file_name().to_string_lossy()))
        .collect();
    sdks.sort();
    sdks
}

/// The highest `netX.Y` a project targets, as the SDK major it needs.
fn required_sdk_major(targets: &[ProjectTarget]) -> Option<(u32, String)> {
    targets
        .iter()
        .flat_map(|t| &t.frameworks)
        .filter_map(|tfm| {
            let version = tfm.strip_prefix("net")?;
            let major: u32 = version.split(['.', '-']).next()?.parse().ok()?;
            // `net48` and friends are .NET Framework, which is out of scope.
            (version.contains('.') && major >= 5).then(|| (major, tfm.clone()))
        })
        .max()
}

#[derive(Debug)]
pub(crate) struct DotnetToolchain {
    id: ProviderId,
}

impl DotnetToolchain {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.csharp/toolchain"),
        }
    }
}

const SDK_DOWNLOAD: &str = "https://dotnet.microsoft.com/download";

impl LanguageProvider for DotnetToolchain {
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
        let missing = |guidance: String| {
            Ok(ToolchainStatus::Missing {
                name: "dotnet".into(),
                guidance: format!("{guidance} Sorite never installs SDKs."),
            })
        };
        let Some(dotnet) = find_on_path("dotnet", request.path_var.as_deref()) else {
            return missing(format!(
                "The .NET SDK was not found on PATH. Install it from {SDK_DOWNLOAD}, then reopen the workspace."
            ));
        };
        let installed = installed_sdks(&dotnet);
        let project = request.project.as_ref();
        let wanted = match project.and_then(|p| global_json(&p.root)) {
            Some(Ok(request)) => Some(request),
            Some(Err(err)) => return missing(format!("global.json could not be read: {err}.")),
            None => None,
        };
        let list = if installed.is_empty() {
            "none".to_owned()
        } else {
            installed
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let selected = match select_sdk(&installed, wanted.as_ref()) {
            Ok(Some(sdk)) => sdk,
            Ok(None) => {
                return missing(match &wanted {
                    Some(w) => format!(
                        "{} asks for SDK {} (rollForward {}), but the installed SDKs are: {list}. Install a matching SDK from {SDK_DOWNLOAD} or change global.json.",
                        w.file.display(),
                        w.version.as_deref().unwrap_or("any"),
                        w.roll_forward
                    ),
                    None => format!(
                        "`dotnet` was found at {}, but it has no SDKs. Install one from {SDK_DOWNLOAD}.",
                        dotnet.display()
                    ),
                });
            }
            Err(err) => return missing(format!("{err}.")),
        };
        if let Some((major, tfm)) = project.and_then(|p| required_sdk_major(&p.targets))
            && selected.major < major
        {
            return missing(format!(
                "The project targets {tfm}, which needs .NET SDK {major} or newer; SDK {selected} would be used. Install it from {SDK_DOWNLOAD}."
            ));
        }
        Ok(ToolchainStatus::Found {
            name: "dotnet".into(),
            path: dotnet,
            version: Some(match &wanted {
                Some(w) => format!(
                    "SDK {selected} (global.json: {}, rollForward {})",
                    w.version.as_deref().unwrap_or("any"),
                    w.roll_forward
                ),
                None => format!("SDK {selected}"),
            }),
        })
    }
}

// ---- tasks -------------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct DotnetTasks {
    id: ProviderId,
}

impl DotnetTasks {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.csharp/dotnet"),
        }
    }
}

/// No telemetry, no banner, and the classic logger whose lines the parser
/// reads.
///
/// No build process outlives the task: a task owns its process group, and
/// everything left in it is killed when `dotnet` exits. A reusable MSBuild
/// worker node or the MSBuild server (on by default from SDK 11) started by
/// one task could otherwise be used by a concurrent build in another task,
/// which then fails when the first task ends and its group is killed.
fn dotnet_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("DOTNET_CLI_TELEMETRY_OPTOUT".to_owned(), "1".to_owned()),
        ("DOTNET_NOLOGO".to_owned(), "1".to_owned()),
        ("MSBUILDTERMINALLOGGER".to_owned(), "off".to_owned()),
        (
            "DOTNET_CLI_USE_MSBUILD_SERVER".to_owned(),
            "false".to_owned(),
        ),
        ("MSBUILDDISABLENODEREUSE".to_owned(), "1".to_owned()),
    ])
}

/// Where a task's file is: a solution (`sln:`) or a project file, relative
/// to the project root, optionally with a target framework (`@net10.0`).
#[derive(Debug, PartialEq, Eq)]
struct TaskRef<'a> {
    verb: &'a str,
    file: Option<&'a str>,
    framework: Option<&'a str>,
}

fn parse_task(id: &str) -> Option<TaskRef<'_>> {
    let (verb, rest) = match id.split_once(':') {
        Some((verb, rest)) => (verb, Some(rest)),
        None => (id, None),
    };
    let (file, framework) = match rest {
        Some(rest) => match rest.rsplit_once('@') {
            Some((file, tfm)) => (Some(file), Some(tfm)),
            None => (Some(rest), None),
        },
        None => (None, None),
    };
    matches!(verb, "build" | "restore" | "run" | "test").then_some(TaskRef {
        verb,
        file,
        framework,
    })
}

static RESULTS: AtomicU64 = AtomicU64::new(0);

/// A fresh folder for one run's TRX files, outside the workspace.
fn results_dir() -> PathBuf {
    std::env::temp_dir().join(format!(
        "axiom-trx-{}-{}",
        std::process::id(),
        RESULTS.fetch_add(1, Ordering::Relaxed)
    ))
}

impl LanguageProvider for DotnetTasks {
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
        let solutions: Vec<&ProjectTarget> = project
            .targets
            .iter()
            .filter(|t| t.kind == TargetKind::Solution)
            .collect();
        // The folder's entry point: its only solution, else its only project.
        let entries: Vec<&ProjectTarget> = if solutions.is_empty() {
            project.targets.iter().collect()
        } else {
            solutions.clone()
        };
        if let [entry] = entries.as_slice() {
            let file = entry.package.clone().unwrap_or_default();
            for (verb, action) in [
                ("build", TaskAction::Build),
                ("test", TaskAction::Test),
                ("restore", TaskAction::Restore),
            ] {
                tasks.push(task(
                    verb.into(),
                    format!("dotnet {verb} {file}"),
                    Some(file.clone()),
                    action,
                ));
            }
        } else {
            for solution in &solutions {
                let file = solution.package.clone().unwrap_or_default();
                for (verb, action) in [("build", TaskAction::Build), ("test", TaskAction::Test)] {
                    tasks.push(task(
                        format!("{verb}:sln:{file}"),
                        format!("dotnet {verb} {file}"),
                        Some(file.clone()),
                        action,
                    ));
                }
            }
        }
        for target in project
            .targets
            .iter()
            .filter(|t| t.kind != TargetKind::Solution)
        {
            let Some(file) = target.package.as_deref() else {
                continue;
            };
            tasks.push(task(
                format!("build:{file}"),
                format!("dotnet build {file}"),
                Some(file.to_owned()),
                TaskAction::Build,
            ));
            let verb = match target.kind {
                TargetKind::Binary => ("run", TaskAction::Run),
                TargetKind::Test => ("test", TaskAction::Test),
                _ => continue,
            };
            let frameworks: Vec<Option<&str>> = if target.frameworks.len() > 1 {
                target.frameworks.iter().map(|f| Some(f.as_str())).collect()
            } else {
                vec![None]
            };
            for framework in frameworks {
                let (suffix, label) = match framework {
                    Some(f) => (format!("@{f}"), format!(" -f {f}")),
                    None => (String::new(), String::new()),
                };
                tasks.push(task(
                    format!("{}:{file}{suffix}", verb.0),
                    format!("dotnet {} {}{label}", verb.0, target.name),
                    Some(target.name.clone()),
                    verb.1,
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
        let unknown = || ProviderError::Invalid(format!("unknown .NET task `{}`", task.id));
        let parsed = parse_task(&task.id).ok_or_else(unknown)?;
        // Ids name files the provider discovered; anything else is refused.
        let file = match parsed.file {
            Some(file) => file.strip_prefix("sln:").unwrap_or(file).to_owned(),
            None => {
                let entries: Vec<&ProjectTarget> = project
                    .targets
                    .iter()
                    .filter(|t| t.kind == TargetKind::Solution)
                    .collect();
                let entries = if entries.is_empty() {
                    project.targets.iter().collect()
                } else {
                    entries
                };
                match entries.as_slice() {
                    [entry] => entry.package.clone().ok_or_else(unknown)?,
                    _ => {
                        return Err(ProviderError::Invalid(
                            "several solutions or projects here; pick one".into(),
                        ));
                    }
                }
            }
        };
        if !project
            .targets
            .iter()
            .any(|t| t.package.as_deref() == Some(file.as_str()))
        {
            return Err(unknown());
        }
        if let Some(framework) = parsed.framework
            && !project.targets.iter().any(|t| {
                t.package.as_deref() == Some(file.as_str())
                    && t.frameworks.iter().any(|f| f == framework)
            })
        {
            return Err(unknown());
        }
        let mut args: Vec<String> = vec![parsed.verb.to_owned()];
        let mut results = None;
        match parsed.verb {
            "run" => args.extend(["--project".to_owned(), file]),
            "test" => {
                let dir = results_dir();
                args.extend([
                    file,
                    "--logger".into(),
                    "trx".into(),
                    "--results-directory".into(),
                    dir.to_string_lossy().into_owned(),
                ]);
                results = Some(dir);
            }
            _ => args.push(file),
        }
        if let Some(framework) = parsed.framework {
            args.extend(["--framework".to_owned(), framework.to_owned()]);
        }
        if parsed.verb != "run" {
            args.push("-nologo".into());
        }
        Ok(TaskPlan {
            invocation: Invocation {
                program: PathBuf::from("dotnet"),
                args,
                cwd: project.root.clone(),
                env: dotnet_env(),
            },
            parser: Box::new(DotnetParser {
                results,
                seen: HashSet::new(),
            }),
        })
    }
}

// ---- output parsing -----------------------------------------------------------------------

/// Reads MSBuild's diagnostic and `Project -> output` lines, and the TRX
/// files `dotnet test` wrote.
#[derive(Debug)]
pub struct DotnetParser {
    /// The run's own TRX folder, read and removed at the end.
    results: Option<PathBuf>,
    /// MSBuild may print a diagnostic more than once.
    seen: HashSet<String>,
}

impl OutputParser for DotnetParser {
    fn line(&mut self, _stream: OutputStream, line: &str, out: &mut Vec<ParsedItem>) {
        if let Some(diagnostic) = msbuild_diagnostic(line) {
            if self.seen.insert(line.trim().to_owned()) {
                out.push(ParsedItem::Diagnostic(diagnostic));
            }
        } else if let Some(artifact) = output_line(line) {
            out.push(ParsedItem::Artifact(artifact));
        }
    }

    fn finish(&mut self, out: &mut Vec<ParsedItem>) {
        let Some(dir) = self.results.take() else {
            return;
        };
        let Ok(read) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut files: Vec<PathBuf> = read
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "trx"))
            .take(MAX_TRX_FILES)
            .collect();
        files.sort();
        for file in files {
            match read_small(&file, MAX_TRX) {
                Some(text) => match parse_trx(&text) {
                    Ok(results) => out.extend(results.into_iter().map(ParsedItem::Test)),
                    Err(err) => out.push(ParsedItem::Malformed(format!("test results: {err}"))),
                },
                None => out.push(ParsedItem::Malformed(
                    "a test results file was too large to read".into(),
                )),
            }
        }
        // Only the folder this parser named, under the temporary folder.
        if dir.starts_with(std::env::temp_dir())
            && dir
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("axiom-trx-"))
        {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// `path(line,col[,endLine,endCol]): error CODE: message [project]`, or a
/// diagnostic with no position (`project.csproj : error NU1101: …`).
fn msbuild_diagnostic(line: &str) -> Option<TaskDiagnostic> {
    let line = line.trim();
    let (head, severity, tail) = [
        (": error ", TaskSeverity::Error),
        (": warning ", TaskSeverity::Warning),
    ]
    .into_iter()
    .find_map(|(marker, severity)| {
        line.split_once(marker)
            .map(|(head, tail)| (head, severity, tail))
    })?;
    let (code, message) = tail.split_once(": ")?;
    if code.is_empty() || code.contains(char::is_whitespace) {
        return None;
    }
    // Drop the trailing ` [/path/project.csproj]`.
    let message = match message.rsplit_once(" [") {
        Some((text, project)) if project.ends_with(']') => text,
        _ => message,
    };
    let head = head.trim_end();
    let (path, line_no, column) = match head.strip_suffix(')').and_then(|h| h.rsplit_once('(')) {
        Some((path, position)) => {
            let mut numbers = position.split(',').map(|n| n.trim().parse::<u32>().ok());
            let line_no = numbers.next()??;
            let column = numbers.next().flatten();
            (path, line_no, column)
        }
        None => (head, 0, None),
    };
    if path.is_empty() {
        return None;
    }
    Some(TaskDiagnostic {
        path: PathBuf::from(path),
        line: line_no,
        column,
        severity,
        message: format!("{code}: {message}"),
    })
}

/// `  Name -> /absolute/path/Name.dll` (MSBuild's output summary line).
fn output_line(line: &str) -> Option<BuildArtifact> {
    let (name, path) = line.trim().split_once(" -> ")?;
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    let path = PathBuf::from(path.trim());
    let extension = path.extension()?.to_string_lossy().to_ascii_lowercase();
    if !path.is_absolute() || !matches!(extension.as_str(), "dll" | "exe") {
        return None;
    }
    Some(BuildArtifact {
        target: name.to_owned(),
        kind: extension,
        executable: path,
        test: false,
    })
}

/// Test results from a TRX (Visual Studio test results) file.
pub(crate) fn parse_trx(text: &str) -> Result<Vec<TestResult>, String> {
    let doc = parse_xml(text)?;
    let mut results = Vec::new();
    for node in doc
        .descendants()
        .filter(|n| n.has_tag_name("UnitTestResult"))
    {
        let Some(name) = node.attribute("testName") else {
            continue;
        };
        let outcome = match node.attribute("outcome").unwrap_or_default() {
            "Passed" => TestOutcome::Passed,
            "NotExecuted" | "Inconclusive" | "Skipped" | "Pending" => TestOutcome::Skipped,
            _ => TestOutcome::Failed,
        };
        let text_of = |tag: &str| {
            node.descendants()
                .find(|n| n.has_tag_name(tag))
                .and_then(|n| n.text())
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty())
        };
        let mut message = text_of("Message");
        if outcome == TestOutcome::Skipped && message.is_none() {
            message = text_of("Text");
        }
        let location = text_of("StackTrace").and_then(|trace| stack_location(&trace));
        results.push(TestResult {
            name: name.to_owned(),
            outcome,
            message,
            location: if outcome == TestOutcome::Failed {
                location
            } else {
                None
            },
        });
    }
    Ok(results)
}

/// The first `in /path/File.cs:line 12` frame of a .NET stack trace.
fn stack_location(trace: &str) -> Option<(PathBuf, u32)> {
    trace.lines().find_map(|frame| {
        let (_, rest) = frame.split_once(" in ")?;
        let (path, line) = rest.rsplit_once(":line ")?;
        let line: u32 = line.trim().parse().ok()?;
        let path = PathBuf::from(path.trim());
        (path.is_absolute()
            && path
                .components()
                .all(|c| !matches!(c, Component::ParentDir)))
        .then_some((path, line))
    })
}

// ---- debugging --------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct DotnetDebug {
    id: ProviderId,
}

impl DotnetDebug {
    pub(crate) fn new() -> Self {
        Self {
            id: id("axiom.csharp/netcoredbg"),
        }
    }
}

impl LanguageProvider for DotnetDebug {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Debug]
    }
    fn debug_plan(&self, config: &DebugConfig) -> Result<LaunchPlan, ProviderError> {
        let path_var = std::env::var_os("PATH");
        let adapter = find_on_path("netcoredbg", path_var.as_deref()).ok_or_else(|| {
            ProviderError::Failed(
                "netcoredbg was not found on PATH. Install it from https://github.com/Samsung/netcoredbg/releases; Sorite does not download it.".into(),
            )
        })?;
        let cwd = match &config.request {
            DebugRequest::Launch { program, .. } => {
                let assembly = program.extension().is_some_and(|e| {
                    e.eq_ignore_ascii_case("dll") || e.eq_ignore_ascii_case("exe")
                });
                if !program.is_absolute() || !program.is_file() || !assembly {
                    return Err(ProviderError::Invalid(format!(
                        "{} is not a built assembly; build the project first",
                        program.display()
                    )));
                }
                program.parent().map(Path::to_path_buf).unwrap_or_default()
            }
            DebugRequest::Attach { .. } => PathBuf::new(),
        };
        // netcoredbg's launch arguments (the `coreclr` configuration): an
        // assembly is started through the `dotnet` host it finds itself.
        let arguments = match &config.request {
            DebugRequest::Launch { program, args } => serde_json::json!({
                "name": config.name,
                "type": "coreclr",
                "request": "launch",
                "program": program,
                "args": args,
                "cwd": cwd,
                "stopAtEntry": false,
                "console": "internalConsole",
                "justMyCode": true,
            }),
            DebugRequest::Attach { process_id } => serde_json::json!({ "processId": process_id }),
        };
        Ok(LaunchPlan {
            adapter: Invocation {
                program: adapter,
                args: vec!["--interpreter=vscode".into()],
                cwd: cwd.clone(),
                env: BTreeMap::new(),
            },
            adapter_id: "coreclr".into(),
            arguments,
            request: config.request.clone(),
            cwd,
            // netcoredbg may call property getters to show a value.
            locals_without_side_effects: false,
        })
    }
}

#[cfg(test)]
mod tests;
