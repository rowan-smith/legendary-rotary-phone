use std::fs;
use std::sync::Arc;

use super::*;
use crate::capability::Capability;

fn registry() -> ProviderRegistry {
    ProviderRegistry::bundled()
}

fn refs(pairs: &[(ProviderRole, &str)]) -> BTreeMap<ProviderRole, String> {
    pairs.iter().map(|(r, id)| (*r, (*id).to_owned())).collect()
}

#[test]
fn provider_ids_are_qualified_and_lowercase() {
    assert_eq!(
        ProviderId::parse("axiom.rust/project").unwrap().owner(),
        "axiom.rust"
    );
    for bad in [
        "rust",
        "axiom/project",
        "Axiom.rust/x",
        "axiom.rust/",
        "/usr/bin/cargo",
        "a.b/c/d",
    ] {
        assert!(ProviderId::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn references_resolve_only_to_registered_providers_with_that_role() {
    let registry = registry();
    let ok = registry
        .resolve(&refs(&[
            (ProviderRole::Project, "axiom.rust/project"),
            (ProviderRole::Semantic, "axiom.rust/rust-analyzer"),
        ]))
        .unwrap();
    assert_eq!(
        ok.get(ProviderRole::Project).unwrap().as_str(),
        "axiom.rust/project"
    );
    let unknown = registry.resolve(&refs(&[(ProviderRole::Project, "axiom.go/project")]));
    assert!(matches!(unknown, Err(ProviderError::Invalid(m)) if m.contains("unknown")));
    let wrong_role = registry.resolve(&refs(&[(ProviderRole::Semantic, "axiom.rust/project")]));
    assert!(matches!(wrong_role, Err(ProviderError::Invalid(m)) if m.contains("does not offer")));
    let not_an_id = registry.resolve(&refs(&[(ProviderRole::Debug, "./run.sh")]));
    assert!(not_an_id.is_err());
}

#[test]
fn duplicate_registration_is_refused() {
    let mut registry = registry();
    let again = registry
        .get(&ProviderId::parse("axiom.rust/project").unwrap())
        .unwrap()
        .clone();
    assert!(registry.register(again).is_err());
}

#[test]
fn absent_capabilities_are_explicit() {
    let registry = registry();
    let project = registry
        .get(&ProviderId::parse("axiom.rust/project").unwrap())
        .unwrap();
    let descriptor = ProjectDescriptor {
        id: "x".into(),
        provider: project.id().clone(),
        root: PathBuf::from("/w"),
        language: LanguageId::new("rust"),
        toolchain: None,
        targets: Vec::new(),
    };
    assert!(matches!(
        project.tasks(&descriptor),
        Err(ProviderError::Unsupported { role: "tasks", .. })
    ));
    assert!(matches!(
        project.semantic(),
        Err(ProviderError::Unsupported {
            role: "semantic",
            ..
        })
    ));
    let config = DebugConfig {
        toolchain: None,
        name: "run".into(),
        project: None,
        request: DebugRequest::Attach { process_id: 1 },
    };
    assert!(matches!(
        project.debug_plan(&config),
        Err(ProviderError::Unsupported { role: "debug", .. })
    ));
    let semantic = registry
        .get(&ProviderId::parse("axiom.rust/rust-analyzer").unwrap())
        .unwrap()
        .semantic()
        .unwrap();
    assert_eq!(semantic.server.id, "rust-analyzer");
    assert!(semantic.capabilities.contains(Capability::Definition));
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// A workspace with Rust, C# and Python projects, plus build output that
/// must be skipped.
fn mixed_workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/core\"]\n",
    );
    write(
        root,
        "crates/core/Cargo.toml",
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\n",
    );
    write(root, "crates/core/src/lib.rs", "");
    write(
        root,
        "target/debug/build/x/Cargo.toml",
        "[package]\nname = \"ignored\"\n",
    );
    write(root, "dotnet/App.sln", "");
    write(root, "dotnet/App/App.csproj", "<Project />");
    write(root, "dotnet/App/bin/Debug/Other.csproj", "<Project />");
    write(
        root,
        "tools/py/pyproject.toml",
        "[project]\nname = \"helper\"\n",
    );
    write(root, "tools/py/setup.py", "raise SystemExit('never run')\n");
    write(
        root,
        "node_modules/pkg/pyproject.toml",
        "[project]\nname = \"ignored\"\n",
    );
    dir
}

#[test]
fn discovers_mixed_projects_from_names_only() {
    let dir = mixed_workspace();
    let cancel = CancelToken::new();
    let snapshot =
        WorkspaceSnapshot::scan(dir.path(), &SnapshotLimits::default(), &cancel).unwrap();
    assert!(!snapshot.truncated);
    let report = discover_all(&bundled_providers(), &snapshot, &cancel).unwrap();
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let found: Vec<_> = report
        .projects
        .iter()
        .map(|p| {
            (
                p.id.as_str(),
                p.language.as_str(),
                p.targets
                    .iter()
                    .map(|t| t.name.as_str())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("axiom.csharp/project#dotnet", "csharp", vec!["App"]),
            ("axiom.csharp/project#dotnet/App", "csharp", vec!["App"]),
            ("axiom.python/project#tools/py", "python", vec!["helper"]),
            // One project per Cargo workspace; members are its targets.
            ("axiom.rust/project#.", "rust", vec!["core"]),
        ]
    );
    let sln = &report.projects[0].targets[0];
    assert_eq!(sln.kind, TargetKind::Solution);
    assert_eq!(report.projects[1].root, dir.path().join("dotnet/App"));
}

#[test]
fn snapshot_limits_truncate_and_links_are_not_followed() {
    let dir = mixed_workspace();
    let cancel = CancelToken::new();
    let tiny = SnapshotLimits {
        max_entries: 3,
        ..SnapshotLimits::default()
    };
    let snapshot = WorkspaceSnapshot::scan(dir.path(), &tiny, &cancel).unwrap();
    assert_eq!(snapshot.entries.len(), 3);
    assert!(snapshot.truncated);
    let report = discover_all(&bundled_providers(), &snapshot, &cancel).unwrap();
    assert!(report.truncated, "discovery says results may be incomplete");

    let shallow = SnapshotLimits {
        max_depth: 0,
        ..SnapshotLimits::default()
    };
    let snapshot = WorkspaceSnapshot::scan(dir.path(), &shallow, &cancel).unwrap();
    assert!(snapshot.entries.iter().all(|e| !e.path.contains('/')));
    assert!(snapshot.truncated);

    #[cfg(unix)]
    {
        let outside = mixed_workspace();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let snapshot =
            WorkspaceSnapshot::scan(dir.path(), &SnapshotLimits::default(), &cancel).unwrap();
        let link = snapshot.entries.iter().find(|e| e.path == "link").unwrap();
        assert!(!link.is_dir, "a link is listed but not entered");
        assert!(!snapshot.entries.iter().any(|e| e.path.starts_with("link/")));
    }
}

#[test]
fn cancellation_stops_scan_and_discovery() {
    let dir = mixed_workspace();
    let cancel = CancelToken::new();
    cancel.cancel();
    assert_eq!(
        WorkspaceSnapshot::scan(dir.path(), &SnapshotLimits::default(), &cancel),
        Err(ProviderError::Cancelled)
    );
    let snapshot = WorkspaceSnapshot::from_paths(dir.path(), &["Cargo.toml"]);
    assert_eq!(
        discover_all(&bundled_providers(), &snapshot, &cancel),
        Err(ProviderError::Cancelled)
    );
}

#[derive(Debug)]
struct Faulty {
    id: ProviderId,
    panic: bool,
}

impl LanguageProvider for Faulty {
    fn id(&self) -> &ProviderId {
        &self.id
    }
    fn roles(&self) -> &[ProviderRole] {
        &[ProviderRole::Project]
    }
    fn discover_projects(
        &self,
        _snapshot: &WorkspaceSnapshot,
        _cancel: &CancelToken,
    ) -> Result<Vec<ProjectDescriptor>, ProviderError> {
        if self.panic {
            panic!("injected provider bug");
        }
        Err(ProviderError::Failed("injected failure".into()))
    }
}

#[test]
fn a_failing_provider_does_not_hide_other_projects() {
    let dir = mixed_workspace();
    let cancel = CancelToken::new();
    let snapshot =
        WorkspaceSnapshot::scan(dir.path(), &SnapshotLimits::default(), &cancel).unwrap();
    let mut providers = bundled_providers();
    providers.insert(
        0,
        Arc::new(Faulty {
            id: ProviderId::parse("test.bad/panics").unwrap(),
            panic: true,
        }),
    );
    providers.push(Arc::new(Faulty {
        id: ProviderId::parse("test.bad/errors").unwrap(),
        panic: false,
    }));
    let report = discover_all(&providers, &snapshot, &cancel).unwrap();
    assert_eq!(report.projects.len(), 4, "other providers still report");
    let failed: Vec<_> = report
        .failures
        .iter()
        .map(|(id, m)| (id.as_str(), m.as_str()))
        .collect();
    assert_eq!(
        failed,
        [
            ("test.bad/panics", "provider panicked"),
            ("test.bad/errors", "injected failure")
        ]
    );
}

#[test]
fn root_lookup_uses_file_and_suffix_markers_within_bounds() {
    let dir = mixed_workspace();
    let markers = [
        RootMarker::Suffix(".csproj"),
        RootMarker::File("Cargo.toml"),
    ];
    let file = dir.path().join("dotnet/App/Program.cs");
    assert_eq!(
        project_root_for(&file, &markers, 8, 512),
        dir.path().join("dotnet/App")
    );
    let file = dir.path().join("crates/core/src/lib.rs");
    assert_eq!(
        project_root_for(&file, &markers, 8, 512),
        dir.path().join("crates/core")
    );
    let file = dir.path().join("tools/py/a.py");
    assert_eq!(
        project_root_for(&file, &[RootMarker::Suffix(".csproj")], 8, 512),
        dir.path().join("tools/py"),
        "falls back to the file's folder"
    );
    // Depth bound: the Cargo.toml two levels up is not considered.
    let file = dir.path().join("crates/core/src/lib.rs");
    assert_eq!(
        project_root_for(&file, &[RootMarker::File("Cargo.toml")], 1, 512),
        dir.path().join("crates/core/src")
    );
}

#[test]
fn root_lookup_resolves_a_bare_relative_name() {
    // `axiom README.md` passes a name whose parent is the empty path; the
    // folder to open must be the current directory, not "".
    let cwd = std::env::current_dir().unwrap();
    let markers = [RootMarker::File("no-such-marker-file")];
    assert_eq!(
        project_root_for(Path::new("README.md"), &markers, 1, 512),
        cwd
    );
}

#[test]
fn toolchains_are_found_on_absolute_path_entries_only() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let exe = bin.join(format!("dotnet{}", std::env::consts::EXE_SUFFIX));
    fs::write(&exe, "").unwrap();
    // An SDK next to the host, as installers lay it out.
    fs::create_dir_all(bin.join("sdk/10.0.100")).unwrap();
    fs::write(bin.join("sdk/10.0.100/dotnet.dll"), "").unwrap();
    let path_var = std::env::join_paths([bin.clone()]).unwrap();
    assert_eq!(find_on_path("dotnet", Some(&path_var)), Some(exe.clone()));
    // A relative entry (such as `.` inside a workspace) is never searched,
    // even when it names the same folder.
    #[cfg(unix)]
    {
        let cwd = std::env::current_dir().unwrap();
        let mut relative = PathBuf::new();
        for _ in cwd.components().skip(1) {
            relative.push("..");
        }
        relative.push(bin.strip_prefix("/").unwrap());
        assert!(
            relative.join(exe.file_name().unwrap()).is_file(),
            "same file, relative entry"
        );
        let relative = std::env::join_paths([relative]).unwrap();
        assert_eq!(find_on_path("dotnet", Some(&relative)), None);
    }

    let registry = registry();
    let toolchain = registry
        .get(&ProviderId::parse("axiom.csharp/toolchain").unwrap())
        .unwrap();
    let request = |path_var| ToolchainRequest {
        project: None,
        path_var,
    };
    assert_eq!(
        toolchain.discover_toolchain(&request(Some(path_var)), &CancelToken::new()),
        Ok(ToolchainStatus::Found {
            name: "dotnet".into(),
            path: exe,
            version: Some("SDK 10.0.100".into())
        })
    );
    let missing = toolchain
        .discover_toolchain(
            &request(Some(std::env::join_paths([dir.path()]).unwrap())),
            &CancelToken::new(),
        )
        .unwrap();
    assert!(
        matches!(missing, ToolchainStatus::Missing { ref guidance, .. } if guidance.contains(".NET SDK"))
    );
}
