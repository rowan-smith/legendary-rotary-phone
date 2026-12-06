use super::*;
use crate::provider::SnapshotLimits;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

const SLN: &str = r#"
Microsoft Visual Studio Solution File, Format Version 12.00
Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Shop.App", "src\Shop.App\Shop.App.csproj", "{11111111-1111-1111-1111-111111111111}"
EndProject
Project("{2150E333-8FDC-42A3-9474-1A3956D46DE8}") = "docs", "docs", "{22222222-2222-2222-2222-222222222222}"
EndProject
Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Shop.Core", "src\Shop.Core\Shop.Core.csproj", "{33333333-3333-3333-3333-333333333333}"
EndProject
Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Shop.Tests", "tests\Shop.Tests\Shop.Tests.csproj", "{44444444-4444-4444-4444-444444444444}"
EndProject
Project("{F2A71F9B-5D33-465A-A702-920D77279786}") = "Legacy", "src\Legacy\Legacy.fsproj", "{55555555-5555-5555-5555-555555555555}"
EndProject
Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Gone", "src\Gone\Gone.csproj", "{66666666-6666-6666-6666-666666666666}"
EndProject
"#;

fn shop(root: &Path) {
    write(root, "Shop.sln", SLN);
    write(
        root,
        "src/Shop.App/Shop.App.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>net10.0</TargetFramework>
  </PropertyGroup>
  <ItemGroup>
    <ProjectReference Include="..\Shop.Core\Shop.Core.csproj" />
  </ItemGroup>
</Project>"#,
    );
    write(
        root,
        "src/Shop.Core/Shop.Core.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFrameworks>net8.0;net10.0</TargetFrameworks>
    <AssemblyName>Shop.Core.Lib</AssemblyName>
  </PropertyGroup>
  <PropertyGroup Condition="'$(Configuration)' == 'Release'">
    <OutputType>Exe</OutputType>
  </PropertyGroup>
</Project>"#,
    );
    write(
        root,
        "tests/Shop.Tests/Shop.Tests.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Microsoft.NET.Test.Sdk" Version="17.14.1" />
    <ProjectReference Include="../../src/Shop.Core/Shop.Core.csproj" />
  </ItemGroup>
</Project>"#,
    );
}

fn snapshot(root: &Path) -> WorkspaceSnapshot {
    WorkspaceSnapshot::scan(root, &SnapshotLimits::default(), &CancelToken::new()).unwrap()
}

fn shape(targets: &[ProjectTarget]) -> Vec<(TargetKind, &str, &str)> {
    targets
        .iter()
        .map(|t| (t.kind, t.name.as_str(), t.package.as_deref().unwrap_or("")))
        .collect()
}

#[test]
fn a_solution_groups_its_projects_with_kinds_frameworks_and_references() {
    let dir = tempfile::tempdir().unwrap();
    shop(dir.path());
    // Not in the solution: its own project, rooted at its folder.
    write(
        dir.path(),
        "tools/Gen/Gen.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk.Web"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>"#,
    );
    let projects = DotnetProjects::new()
        .discover_projects(&snapshot(dir.path()), &CancelToken::new())
        .unwrap();
    let ids: Vec<&str> = projects.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        ["axiom.csharp/project#.", "axiom.csharp/project#tools/Gen"]
    );
    let shop = &projects[0];
    assert_eq!(
        shape(&shop.targets),
        [
            (TargetKind::Solution, "Shop", "Shop.sln"),
            (
                TargetKind::Binary,
                "Shop.App",
                "src/Shop.App/Shop.App.csproj"
            ),
            (
                TargetKind::Library,
                "Shop.Core.Lib",
                "src/Shop.Core/Shop.Core.csproj"
            ),
            (
                TargetKind::Test,
                "Shop.Tests",
                "tests/Shop.Tests/Shop.Tests.csproj"
            ),
        ]
    );
    let by_name = |name: &str| shop.targets.iter().find(|t| t.name == name).unwrap();
    assert_eq!(by_name("Shop.App").references, ["Shop.Core.Lib"]);
    assert_eq!(by_name("Shop.Tests").references, ["Shop.Core.Lib"]);
    assert_eq!(by_name("Shop.Core.Lib").frameworks, ["net8.0", "net10.0"]);
    assert_eq!(
        by_name("Shop.Core.Lib").unresolved,
        ["OutputType depends on a condition or another property"],
        "conditions are reported, never evaluated"
    );
    let solution = by_name("Shop");
    assert!(
        solution
            .unresolved
            .iter()
            .any(|u| u.contains("Legacy.fsproj"))
    );
    assert!(
        solution
            .unresolved
            .iter()
            .any(|u| u.contains("Gone.csproj"))
    );
    // The Web SDK makes an executable without saying so.
    assert_eq!(projects[1].targets[0].kind, TargetKind::Binary);
}

#[test]
fn slnx_is_read_as_xml_and_dtds_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    shop(dir.path());
    std::fs::remove_file(dir.path().join("Shop.sln")).unwrap();
    write(
        dir.path(),
        "Shop.slnx",
        r#"<Solution>
  <Folder Name="/src/">
    <Project Path="src/Shop.App/Shop.App.csproj" />
    <Project Path="src\Shop.Core\Shop.Core.csproj" />
  </Folder>
  <Project Path="tests/Shop.Tests/Shop.Tests.csproj" />
</Solution>"#,
    );
    let solution = read_solution(dir.path(), "Shop.slnx");
    assert_eq!(
        solution.projects,
        [
            "src/Shop.App/Shop.App.csproj",
            "src/Shop.Core/Shop.Core.csproj",
            "tests/Shop.Tests/Shop.Tests.csproj"
        ]
    );
    assert!(solution.unresolved.is_empty(), "{:?}", solution.unresolved);

    // An external entity is never resolved: documents with a DTD are refused.
    write(dir.path(), "secret.txt", "TOP SECRET");
    write(
        dir.path(),
        "Evil/Evil.csproj",
        r#"<?xml version="1.0"?>
<!DOCTYPE Project [ <!ENTITY leak SYSTEM "../secret.txt"> ]>
<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><AssemblyName>&leak;</AssemblyName></PropertyGroup></Project>"#,
    );
    let evil = read_csproj(dir.path(), "Evil/Evil.csproj", false);
    assert_eq!(evil.name, "Evil");
    assert!(
        evil.unresolved[0].starts_with("not valid XML"),
        "{:?}",
        evil.unresolved
    );
    let slnx = read_solution(dir.path(), "Shop.slnx");
    assert_eq!(slnx.projects.len(), 3);
}

#[test]
fn unresolvable_facts_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "Directory.Build.props", "<Project />");
    write(
        dir.path(),
        "a/A.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>$(Tfm)</TargetFramework></PropertyGroup>
<ItemGroup><ProjectReference Include="../../../outside/B.csproj" /><ProjectReference Include="$(Root)/C.csproj" /></ItemGroup></Project>"#,
    );
    let project = read_csproj(dir.path(), "a/A.csproj", true);
    assert!(project.frameworks.is_empty());
    assert_eq!(project.unresolved.len(), 4, "{:?}", project.unresolved);
    assert!(project.references.is_empty());
    let projects = DotnetProjects::new()
        .discover_projects(&snapshot(dir.path()), &CancelToken::new())
        .unwrap();
    assert!(
        projects[0].targets[0]
            .unresolved
            .iter()
            .any(|u| u.contains("Directory.Build.props"))
    );
}

fn v(text: &str) -> SdkVersion {
    SdkVersion::parse(text).unwrap()
}

fn request(version: Option<&str>, roll: &str, pre: bool) -> SdkRequest {
    SdkRequest {
        file: PathBuf::from("global.json"),
        version: version.map(str::to_owned),
        roll_forward: roll.into(),
        allow_prerelease: pre,
    }
}

#[test]
fn sdk_selection_follows_roll_forward_policies() {
    let installed: Vec<SdkVersion> = [
        "8.0.100",
        "8.0.105",
        "8.0.204",
        "8.0.303",
        "9.0.102",
        "10.0.100-rc.2.25502.107",
        "10.0.115",
    ]
    .iter()
    .map(|s| v(s))
    .collect();
    let pick = |version: &str, roll: &str| {
        select_sdk(&installed, Some(&request(Some(version), roll, false)))
            .unwrap()
            .map(|v| v.to_string())
    };
    assert_eq!(pick("8.0.100", "disable").as_deref(), Some("8.0.100"));
    assert_eq!(pick("8.0.101", "disable"), None);
    assert_eq!(pick("8.0.100", "patch").as_deref(), Some("8.0.100"));
    assert_eq!(pick("8.0.101", "patch").as_deref(), Some("8.0.105"));
    assert_eq!(pick("8.0.100", "latestPatch").as_deref(), Some("8.0.105"));
    assert_eq!(pick("8.0.106", "latestPatch"), None);
    assert_eq!(pick("8.0.106", "feature").as_deref(), Some("8.0.204"));
    assert_eq!(pick("8.0.100", "latestFeature").as_deref(), Some("8.0.303"));
    assert_eq!(pick("8.0.400", "minor"), None, "no 8.x above 8.0.4xx");
    assert_eq!(pick("8.0.400", "major").as_deref(), Some("9.0.102"));
    assert_eq!(pick("8.0.100", "latestMajor").as_deref(), Some("10.0.115"));
    assert!(
        select_sdk(
            &installed,
            Some(&request(Some("8.0.100"), "sideways", true))
        )
        .is_err()
    );
    // Previews only when allowed.
    let previews = [v("10.0.100-rc.2.25502.107")];
    assert_eq!(
        select_sdk(
            &previews,
            Some(&request(Some("10.0.100-rc.1"), "latestPatch", true))
        )
        .unwrap()
        .map(|v| v.to_string())
        .as_deref(),
        Some("10.0.100-rc.2.25502.107")
    );
    assert_eq!(
        select_sdk(
            &previews,
            Some(&request(Some("10.0.100-rc.1"), "latestPatch", false))
        )
        .unwrap(),
        None
    );
    // No global.json: the newest.
    assert_eq!(select_sdk(&installed, None).unwrap(), Some(v("10.0.115")));
}

/// A fake `dotnet` host with SDK folders; nothing is run.
fn fake_dotnet(dir: &Path, sdks: &[&str]) -> std::ffi::OsString {
    let home = dir.join("dotnet-home");
    write(
        &home,
        &format!("dotnet{}", std::env::consts::EXE_SUFFIX),
        "",
    );
    for sdk in sdks {
        write(&home, &format!("sdk/{sdk}/dotnet.dll"), "");
    }
    home.into_os_string()
}

fn status(project_dir: &Path, path: std::ffi::OsString, tfm: &str) -> ToolchainStatus {
    let project = ProjectDescriptor {
        id: "axiom.csharp/project#.".into(),
        provider: id("axiom.csharp/project"),
        root: project_dir.to_path_buf(),
        language: LanguageId::new("csharp"),
        toolchain: None,
        targets: vec![ProjectTarget {
            name: "App".into(),
            kind: TargetKind::Binary,
            frameworks: vec![tfm.into()],
            ..Default::default()
        }],
    };
    DotnetToolchain::new()
        .discover_toolchain(
            &ToolchainRequest {
                project: Some(project),
                path_var: Some(path),
            },
            &CancelToken::new(),
        )
        .unwrap()
}

#[test]
fn toolchain_reports_the_selected_sdk_and_explains_mismatches() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let path = fake_dotnet(dir.path(), &["8.0.404", "10.0.115"]);

    match status(&work, path.clone(), "net10.0") {
        ToolchainStatus::Found { version, .. } => {
            assert_eq!(version.as_deref(), Some("SDK 10.0.115"));
        }
        other => panic!("{other:?}"),
    }
    write(
        &work,
        "global.json",
        r#"{ "sdk": { "version": "8.0.400" } }"#,
    );
    match status(&work, path.clone(), "net8.0") {
        ToolchainStatus::Found { version, .. } => assert_eq!(
            version.as_deref(),
            Some("SDK 8.0.404 (global.json: 8.0.400, rollForward latestPatch)")
        ),
        other => panic!("{other:?}"),
    }
    // The pinned SDK is too old for the project's framework.
    match status(&work, path.clone(), "net10.0") {
        ToolchainStatus::Missing { guidance, .. } => {
            assert!(
                guidance.contains("targets net10.0, which needs .NET SDK 10"),
                "{guidance}"
            );
        }
        other => panic!("{other:?}"),
    }
    write(
        &work,
        "global.json",
        r#"{ "sdk": { "version": "9.0.100", "rollForward": "disable" } }"#,
    );
    match status(&work, path.clone(), "net8.0") {
        ToolchainStatus::Missing { guidance, .. } => {
            assert!(
                guidance.contains("asks for SDK 9.0.100 (rollForward disable)"),
                "{guidance}"
            );
            assert!(guidance.contains("8.0.404, 10.0.115"), "{guidance}");
            assert!(guidance.contains("never installs"), "{guidance}");
        }
        other => panic!("{other:?}"),
    }
    write(&work, "global.json", "{ not json");
    assert!(matches!(
        status(&work, path, "net8.0"),
        ToolchainStatus::Missing { .. }
    ));
    let empty = dir.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    match status(&work, empty.into_os_string(), "net8.0") {
        ToolchainStatus::Missing { guidance, .. } => {
            assert!(guidance.contains("not found on PATH"))
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn tasks_name_discovered_files_and_frameworks_only() {
    let dir = tempfile::tempdir().unwrap();
    shop(dir.path());
    let project = DotnetProjects::new()
        .discover_projects(&snapshot(dir.path()), &CancelToken::new())
        .unwrap()
        .remove(0);
    let provider = DotnetTasks::new();
    let tasks = provider.tasks(&project).unwrap();
    let ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
    for id in [
        "build",
        "test",
        "restore",
        "run:src/Shop.App/Shop.App.csproj",
        "test:tests/Shop.Tests/Shop.Tests.csproj",
        "build:src/Shop.Core/Shop.Core.csproj",
    ] {
        assert!(ids.contains(&id), "{id} in {ids:?}");
    }
    let argv = |id: &str| {
        let task = tasks.iter().find(|t| t.id == id).unwrap();
        provider
            .resolve_task(&project, task)
            .map(|plan| plan.invocation)
    };
    let build = argv("build").unwrap();
    assert_eq!(build.program, PathBuf::from("dotnet"));
    assert_eq!(build.args, ["build", "Shop.sln", "-nologo"]);
    assert_eq!(build.cwd, project.root);
    assert_eq!(
        build
            .env
            .get("DOTNET_CLI_TELEMETRY_OPTOUT")
            .map(String::as_str),
        Some("1")
    );
    // No shared build processes outlive the task's process group.
    assert_eq!(
        build
            .env
            .get("DOTNET_CLI_USE_MSBUILD_SERVER")
            .map(String::as_str),
        Some("false")
    );
    assert_eq!(
        build.env.get("MSBUILDDISABLENODEREUSE").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        argv("run:src/Shop.App/Shop.App.csproj").unwrap().args,
        ["run", "--project", "src/Shop.App/Shop.App.csproj"]
    );
    let test = argv("test:tests/Shop.Tests/Shop.Tests.csproj").unwrap();
    assert_eq!(
        test.args[..4],
        [
            "test",
            "tests/Shop.Tests/Shop.Tests.csproj",
            "--logger",
            "trx"
        ]
    );
    assert!(Path::new(&test.args[5]).starts_with(std::env::temp_dir()));

    // Ids that name anything the provider did not discover are refused.
    for bad in [
        "build:../../etc/passwd",
        "run:Other.csproj",
        "test:tests/Shop.Tests/Shop.Tests.csproj@net99.0",
        "publish",
    ] {
        let task = TaskDescriptor {
            id: bad.into(),
            ..tasks[0].clone()
        };
        assert!(provider.resolve_task(&project, &task).is_err(), "{bad}");
    }
}

#[test]
fn several_frameworks_get_a_task_each() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "Multi.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>Exe</OutputType><TargetFrameworks>net8.0;net10.0</TargetFrameworks></PropertyGroup></Project>"#,
    );
    let project = DotnetProjects::new()
        .discover_projects(&snapshot(dir.path()), &CancelToken::new())
        .unwrap()
        .remove(0);
    let provider = DotnetTasks::new();
    let tasks = provider.tasks(&project).unwrap();
    let ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
    assert!(ids.contains(&"run:Multi.csproj@net8.0"), "{ids:?}");
    assert!(ids.contains(&"run:Multi.csproj@net10.0"), "{ids:?}");
    assert!(!ids.contains(&"run:Multi.csproj"), "no implicit choice");
    let task = tasks
        .iter()
        .find(|t| t.id == "run:Multi.csproj@net8.0")
        .unwrap();
    assert_eq!(
        provider
            .resolve_task(&project, task)
            .unwrap()
            .invocation
            .args,
        ["run", "--project", "Multi.csproj", "--framework", "net8.0"]
    );
}

/// `/w/...` as an absolute path on this platform (`C:/w/...` on Windows,
/// where a path without a drive is not absolute).
fn w(text: &str) -> String {
    if cfg!(windows) {
        text.replace("/w/", "C:/w/")
    } else {
        text.to_owned()
    }
}

#[test]
fn msbuild_lines_become_problems_and_artifacts() {
    let mut parser = DotnetParser {
        results: None,
        seen: HashSet::new(),
    };
    let mut out = Vec::new();
    for line in [
        "/w/src/App/Program.cs(3,17): error CS0103: The name 'missing' does not exist in the current context [/w/src/App/App.csproj]",
        "/w/src/App/Program.cs(3,17): error CS0103: The name 'missing' does not exist in the current context [/w/src/App/App.csproj]",
        "/w/src/App/Util.cs(10,5,10,9): warning CS0168: The variable 'x' is declared but never used [/w/src/App/App.csproj]",
        "/w/src/App/App.csproj : error NU1101: Unable to find package Nope. [/w/Shop.sln]",
        "  App -> /w/src/App/bin/Debug/net10.0/App.dll",
        "Build succeeded.",
        "  Restored /w/src/App/App.csproj (in 120 ms).",
        "  Determining projects to restore...",
    ] {
        parser.line(OutputStream::Stdout, &w(line), &mut out);
    }
    let diagnostics: Vec<&TaskDiagnostic> = out
        .iter()
        .filter_map(|i| match i {
            ParsedItem::Diagnostic(d) => Some(d),
            _ => None,
        })
        .collect();
    assert_eq!(diagnostics.len(), 3, "duplicates are dropped: {out:?}");
    assert_eq!(
        diagnostics[0].path,
        PathBuf::from(w("/w/src/App/Program.cs"))
    );
    assert_eq!((diagnostics[0].line, diagnostics[0].column), (3, Some(17)));
    assert_eq!(
        diagnostics[0].message,
        "CS0103: The name 'missing' does not exist in the current context"
    );
    assert_eq!(diagnostics[1].severity, TaskSeverity::Warning);
    assert_eq!(diagnostics[1].line, 10);
    assert_eq!(diagnostics[2].line, 0, "no position");
    assert!(out.iter().any(|i| matches!(
        i,
        ParsedItem::Artifact(a) if a.target == "App" && a.executable == Path::new(&w("/w/src/App/bin/Debug/net10.0/App.dll"))
    )));
}

const TRX: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun xmlns="http://microsoft.com/schemas/VisualStudio/TeamTest/2010">
  <Results>
    <UnitTestResult testName="Shop.Tests.CartTests.Adds" outcome="Passed" />
    <UnitTestResult testName="Shop.Tests.CartTests.Totals" outcome="Failed">
      <Output><ErrorInfo>
        <Message>Assert.Equal() Failure: Values differ
Expected: 3
Actual:   2</Message>
        <StackTrace>   at Shop.Tests.CartTests.Totals() in /w/tests/Shop.Tests/CartTests.cs:line 14
   at System.RuntimeMethodHandle.InvokeMethod(Object target)</StackTrace>
      </ErrorInfo></Output>
    </UnitTestResult>
    <UnitTestResult testName="Shop.Tests.CartTests.Later" outcome="NotExecuted">
      <Output><StdOut>skipped</StdOut></Output>
    </UnitTestResult>
  </Results>
</TestRun>"#;

#[test]
fn trx_results_are_read_and_their_folder_removed() {
    let results = parse_trx(&w(TRX)).unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].outcome, TestOutcome::Passed);
    assert_eq!(results[1].outcome, TestOutcome::Failed);
    assert!(
        results[1]
            .message
            .as_deref()
            .unwrap()
            .contains("Expected: 3")
    );
    assert_eq!(
        results[1].location,
        Some((PathBuf::from(w("/w/tests/Shop.Tests/CartTests.cs")), 14))
    );
    assert_eq!(results[2].outcome, TestOutcome::Skipped);

    let dir = results_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("run.trx"), TRX).unwrap();
    std::fs::write(
        dir.join("bad.trx"),
        "<!DOCTYPE x [<!ENTITY a 'b'>]><x>&a;</x>",
    )
    .unwrap();
    let mut parser = DotnetParser {
        results: Some(dir.clone()),
        seen: HashSet::new(),
    };
    let mut out = Vec::new();
    parser.finish(&mut out);
    assert_eq!(
        out.iter()
            .filter(|i| matches!(i, ParsedItem::Test(_)))
            .count(),
        3
    );
    assert_eq!(
        out.iter()
            .filter(|i| matches!(i, ParsedItem::Malformed(_)))
            .count(),
        1,
        "the DTD file is refused"
    );
    assert!(!dir.exists());
}

#[test]
fn debug_plans_need_a_built_assembly() {
    let dir = tempfile::tempdir().unwrap();
    let missing = DebugConfig {
        toolchain: None,
        name: "App".into(),
        project: None,
        request: DebugRequest::Launch {
            program: dir.path().join("App.dll"),
            args: Vec::new(),
        },
    };
    let err = DotnetDebug::new()
        .debug_plan(&missing)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("netcoredbg was not found") || err.contains("not a built assembly"),
        "{err}"
    );
}

#[test]
fn relative_paths_are_normalised_without_the_disk() {
    assert_eq!(
        join_relative("src/App", "..\\Core\\Core.csproj").as_deref(),
        Some("src/Core/Core.csproj")
    );
    assert_eq!(
        join_relative("", "./a/b.csproj").as_deref(),
        Some("a/b.csproj")
    );
    assert_eq!(join_relative("a", "../../b.csproj"), None);
    assert_eq!(
        parse_task("run:src/A.csproj@net10.0"),
        Some(TaskRef {
            verb: "run",
            file: Some("src/A.csproj"),
            framework: Some("net10.0")
        })
    );
    assert_eq!(parse_task("publish"), None);
}
