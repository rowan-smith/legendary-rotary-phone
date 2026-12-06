//! The .NET vertical slice against the real SDK: solution discovery
//! (`.slnx` and `.sln`), SDK selection with `global.json`, `dotnet` tasks
//! (build, run, test, failures, artifacts, a missing SDK, untrusted
//! folders) and csharp-ls (diagnostics, hover, completion, definition).
//!
//! Every test needs the .NET SDK (`dotnet`) on PATH and network access to
//! nuget.org for the test project's packages; the language-server test
//! also needs `csharp-ls`. They are opt-in:
//! `cargo test -p ide-core --test dotnet_real -- --ignored`. CI runs them
//! in the real-toolchains job.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ide_core::config::ConfigPaths;
use ide_core::documents::DocumentId;
use ide_core::languages::lsp::ServiceState;
use ide_core::languages::lsp::semantic::CompletionTrigger;
use ide_core::languages::provider::{
    DebugRequest, OutputStream, TargetKind, TaskSeverity, TestOutcome, ToolchainStatus,
};
use ide_core::tasks::{EnvOverride, RunId, RunState, TaskId};
use ide_core::text::{Selection, TextPosition};
use ide_core::{Ide, IdeEvent, IdeOptions, ProjectsState, SemanticStatus};

const CORE: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net10.0</TargetFramework><Nullable>enable</Nullable></PropertyGroup>
</Project>
"#;

const PRICING: &str = "namespace Shop.Core;

public static class Pricing
{
    /// <summary>Adds 20% VAT to a net price.</summary>
    public static decimal WithVat(decimal net) => net * 1.2m;
}
";

const APP: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net10.0</TargetFramework></PropertyGroup>
  <ItemGroup><ProjectReference Include="..\Shop.Core\Shop.Core.csproj" /></ItemGroup>
</Project>
"#;

const PROGRAM: &str = "using Shop.Core;

System.Console.WriteLine($\"total={Pricing.WithVat(10m)}\");
";

const TESTS: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup><TargetFramework>net10.0</TargetFramework><IsPackable>false</IsPackable></PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Microsoft.NET.Test.Sdk" Version="18.12.0" />
    <PackageReference Include="xunit" Version="2.9.3" />
    <PackageReference Include="xunit.runner.visualstudio" Version="3.1.5" />
  </ItemGroup>
  <ItemGroup><ProjectReference Include="../../src/Shop.Core/Shop.Core.csproj" /></ItemGroup>
</Project>
"#;

fn pricing_tests(expected: &str) -> String {
    format!(
        "using Shop.Core;
using Xunit;

namespace Shop.Tests;

public class PricingTests
{{
    [Fact]
    public void AddsVat() => Assert.Equal({expected}m, Pricing.WithVat(10m));

    [Fact(Skip = \"later\")]
    public void Later() {{ }}
}}
"
    )
}

const SLNX: &str = r#"<Solution>
  <Folder Name="/src/">
    <Project Path="src/Shop.App/Shop.App.csproj" />
    <Project Path="src/Shop.Core/Shop.Core.csproj" />
  </Folder>
  <Project Path="tests/Shop.Tests/Shop.Tests.csproj" />
</Solution>
"#;

const SLN: &str = r#"
Microsoft Visual Studio Solution File, Format Version 12.00
Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Shop.App", "src\Shop.App\Shop.App.csproj", "{11111111-1111-1111-1111-111111111111}"
EndProject
Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Shop.Core", "src\Shop.Core\Shop.Core.csproj", "{22222222-2222-2222-2222-222222222222}"
EndProject
Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Shop.Tests", "tests\Shop.Tests\Shop.Tests.csproj", "{33333333-3333-3333-3333-333333333333}"
EndProject
"#;

struct Fixture {
    dir: tempfile::TempDir,
    root: PathBuf,
    config: PathBuf,
}

impl Fixture {
    fn write(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// A solution: library `Shop.Core`, console app `Shop.App` and xunit tests
/// `Shop.Tests`, both referencing the library. `slnx` picks the format.
fn fixture(slnx: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("shop");
    fs::create_dir_all(&root).unwrap();
    let f = Fixture {
        root: ide_core::workspace::canonicalize(&root).unwrap(),
        config: dir.path().join("config"),
        dir,
    };
    if slnx {
        f.write("Shop.slnx", SLNX);
    } else {
        f.write("Shop.sln", SLN);
    }
    f.write("src/Shop.Core/Shop.Core.csproj", CORE);
    f.write("src/Shop.Core/Pricing.cs", PRICING);
    f.write("src/Shop.App/Shop.App.csproj", APP);
    f.write("src/Shop.App/Program.cs", PROGRAM);
    f.write("tests/Shop.Tests/Shop.Tests.csproj", TESTS);
    f.write("tests/Shop.Tests/PricingTests.cs", &pricing_tests("12"));
    f
}

fn ide(f: &Fixture, trusted: bool) -> Ide {
    let mut ide = Ide::new(IdeOptions::new(ConfigPaths::at(&f.config)));
    ide.open_workspace(&f.root).unwrap();
    if trusted {
        ide.set_workspace_trust(true).unwrap();
    }
    ide
}

fn wait(ide: &mut Ide, what: &str, limit: Duration, mut done: impl FnMut(&Ide) -> bool) {
    let deadline = Instant::now() + limit;
    loop {
        ide.poll(Instant::now());
        if done(ide) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn discover(ide: &mut Ide) {
    ide.request_projects().unwrap();
    wait(ide, "project discovery", Duration::from_secs(30), |ide| {
        matches!(ide.projects(), ProjectsState::Ready(_))
    });
}

fn task(ide: &Ide, suffix: &str) -> TaskId {
    let ids: Vec<TaskId> = ide.task_configs().iter().map(|c| c.id.clone()).collect();
    ids.iter()
        .find(|id| id.0.ends_with(&format!("#{suffix}")))
        .unwrap_or_else(|| panic!("no task `{suffix}` in {ids:?}"))
        .clone()
}

fn run(ide: &mut Ide, suffix: &str) -> (RunId, RunState) {
    let id = task(ide, suffix);
    let run = ide.run_task(&id).unwrap();
    wait(ide, suffix, Duration::from_secs(600), |ide| {
        !ide.task_run(run).unwrap().state.is_active()
    });
    (run, ide.task_run(run).unwrap().state)
}

fn succeeded(state: &RunState) -> bool {
    matches!(state, RunState::Exited { success: true, .. })
}

fn output(ide: &Ide, run: RunId) -> String {
    format!(
        "{}\n{}",
        ide.task_output(run, OutputStream::Stdout).unwrap(),
        ide.task_output(run, OutputStream::Stderr).unwrap()
    )
}

#[test]
#[ignore = "requires the .NET SDK on PATH"]
fn solutions_are_discovered_statically_in_both_formats() {
    for slnx in [true, false] {
        let f = fixture(slnx);
        let mut ide = ide(&f, false);
        discover(&mut ide);
        let ProjectsState::Ready(report) = ide.projects() else {
            unreachable!()
        };
        let csharp: Vec<_> = report
            .projects
            .iter()
            .filter(|p| p.language.as_str() == "csharp")
            .collect();
        assert_eq!(csharp.len(), 1, "{csharp:?}");
        let project = csharp[0];
        assert_eq!(project.root, f.root);
        let shape: Vec<(TargetKind, &str)> = project
            .targets
            .iter()
            .map(|t| (t.kind, t.name.as_str()))
            .collect();
        assert_eq!(
            shape,
            [
                (TargetKind::Solution, "Shop"),
                (TargetKind::Binary, "Shop.App"),
                (TargetKind::Library, "Shop.Core"),
                (TargetKind::Test, "Shop.Tests"),
            ]
        );
        let app = &project.targets[1];
        assert_eq!(app.references, ["Shop.Core"]);
        assert_eq!(app.frameworks, ["net10.0"]);
        assert!(
            project.targets.iter().all(|t| t.unresolved.is_empty()),
            "{:?}",
            project.targets
        );
        // The SDK is read from disk, not by running `dotnet`.
        match ide.toolchain_status(&project.id) {
            Some(Ok(ToolchainStatus::Found { version, .. })) => {
                assert!(version.as_deref().is_some_and(|v| v.starts_with("SDK ")));
            }
            other => panic!("{other:?}"),
        }
        assert!(!f.root.join("src/Shop.App/obj").exists(), "nothing was run");
    }
}

/// Diagnostics for a failed build: the installed SDKs, a cold build of a
/// fresh copy of the fixture outside Sorite (does a first build fail on its
/// own?), and the same build again in the fixture itself, all with normal
/// verbosity.
fn direct_build(f: &Fixture) -> String {
    let run = |cwd: &std::path::Path, args: &[&str]| {
        std::process::Command::new("dotnet")
            .args(args)
            .current_dir(cwd)
            .env("MSBUILDTERMINALLOGGER", "off")
            .output()
            .map(|o| {
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                let lines: Vec<&str> = text.lines().collect();
                let tail = lines[lines.len().saturating_sub(80)..].join("\n");
                format!("({}) {tail}", o.status)
            })
            .unwrap_or_else(|e| e.to_string())
    };
    let fresh = tempfile::tempdir().unwrap();
    copy_sources(&f.root, fresh.path());
    let like_axiom_env = tempfile::tempdir().unwrap();
    copy_sources(&f.root, like_axiom_env.path());
    let like_axiom_group = tempfile::tempdir().unwrap();
    copy_sources(&f.root, like_axiom_group.path());
    let dropped: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.to_str().map(str::to_owned))
        .filter(|name| looks_secret(name))
        .collect();
    format!(
        "dotnet --version: {}\ndotnet --list-sdks: {}\ncold build of a fresh copy: {}\ndotnet build again in the fixture: {}\nvariables Sorite withholds (names only): {dropped:?}\nfresh copy, Sorite's arguments and environment: {}\nfresh copy, Sorite's arguments, full environment, own process group, no stdin: {}",
        run(&f.root, &["--version"]),
        run(&f.root, &["--list-sdks"]),
        run(fresh.path(), &["build", "Shop.slnx", "-nologo", "-v:m"]),
        run(&f.root, &["build", "Shop.slnx", "-nologo", "-v:m"]),
        like_axiom(like_axiom_env.path(), true),
        like_axiom(like_axiom_group.path(), false),
    )
}

/// The supervisor's secret-name markers (ide-process `SECRET_MARKERS`).
fn looks_secret(name: &str) -> bool {
    const MARKERS: &[&str] = &[
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "CREDENTIAL",
        "AUTH",
        "SESSION",
        "COOKIE",
    ];
    let upper = name.to_ascii_uppercase();
    MARKERS.iter().any(|m| upper.contains(m))
}

/// `dotnet build Shop.slnx -nologo` started the way the task runner starts
/// it: its own process group, no stdin, the provider's variables, and (when
/// `filtered`) the inherited environment without secret-like names.
fn like_axiom(cwd: &std::path::Path, filtered: bool) -> String {
    let mut command = std::process::Command::new("dotnet");
    command
        .args(["build", "Shop.slnx", "-nologo"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    if filtered {
        command.env_clear();
        command.envs(
            std::env::vars_os()
                .filter(|(name, _)| name.to_str().is_some_and(|name| !looks_secret(name))),
        );
    }
    command
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_NOLOGO", "1")
        .env("MSBUILDTERMINALLOGGER", "off")
        .env("DOTNET_CLI_USE_MSBUILD_SERVER", "false")
        .env("MSBUILDDISABLENODEREUSE", "1");
    command
        .output()
        .map(|o| {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
            let lines: Vec<&str> = text.lines().collect();
            let tail = lines[lines.len().saturating_sub(40)..].join("\n");
            format!("({}) {tail}", o.status)
        })
        .unwrap_or_else(|e| e.to_string())
}

/// Copy a source tree without build output.
fn copy_sources(from: &std::path::Path, to: &std::path::Path) {
    for entry in fs::read_dir(from).unwrap().flatten() {
        let name = entry.file_name();
        if name == "bin" || name == "obj" {
            continue;
        }
        let target = to.join(&name);
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_sources(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Two folders, two tasks at once: a restore that ends while a build in
/// another folder is still running. A build process left by the first task
/// (a reusable MSBuild node, or the MSBuild server that SDK 11 starts by
/// default) is killed with that task's process group; the build must not
/// depend on it. Before the fix this failed on SDK 11 with only the
/// restore lines and exit code 1.
#[test]
#[ignore = "requires the .NET SDK on PATH and nuget.org"]
fn a_task_ending_never_breaks_a_build_running_in_another_folder() {
    for round in 0..2 {
        let (a, b) = (fixture(true), fixture(true));
        let (mut ide_a, mut ide_b) = (ide(&a, true), ide(&b, true));
        discover(&mut ide_a);
        discover(&mut ide_b);
        let restore = ide_b.run_task(&task(&ide_b, "restore")).unwrap();
        let build = ide_a.run_task(&task(&ide_a, "build")).unwrap();
        wait(&mut ide_b, "restore", Duration::from_secs(600), |ide| {
            !ide.task_run(restore).unwrap().state.is_active()
        });
        wait(&mut ide_a, "build", Duration::from_secs(600), |ide| {
            !ide.task_run(build).unwrap().state.is_active()
        });
        let state = ide_b.task_run(restore).unwrap().state;
        assert!(
            succeeded(&state),
            "round {round}: restore {state:?}\n{}",
            output(&ide_b, restore)
        );
        let state = ide_a.task_run(build).unwrap().state;
        assert!(
            succeeded(&state),
            "round {round}: build {state:?}\n{}",
            output(&ide_a, build)
        );
    }
}

#[test]
#[ignore = "requires the .NET SDK on PATH and nuget.org"]
fn dotnet_tasks_build_run_and_test_with_structured_results() {
    let f = fixture(true);
    let mut ide = ide(&f, true);
    discover(&mut ide);

    let (build, state) = run(&mut ide, "build");
    assert!(
        succeeded(&state),
        "{state:?}\n{}\n--- the same build, run directly (minimal verbosity):\n{}",
        output(&ide, build),
        direct_build(&f)
    );
    let view = ide.task_run(build).unwrap();
    assert!(
        view.problems
            .iter()
            .all(|p| p.diagnostic.severity != TaskSeverity::Error),
        "{:?}",
        view.problems
    );
    let app = view
        .artifacts
        .iter()
        .find(|a| a.target == "Shop.App")
        .unwrap_or_else(|| panic!("{:?}", view.artifacts));
    assert!(app.executable.is_file());
    assert!(app.executable.starts_with(f.root.join("src/Shop.App/bin")));

    let (run_app, state) = run(&mut ide, "run:src/Shop.App/Shop.App.csproj");
    assert!(succeeded(&state), "{state:?}\n{}", output(&ide, run_app));
    assert!(output(&ide, run_app).contains("total=12.0"));

    let (tests, state) = run(&mut ide, "test:tests/Shop.Tests/Shop.Tests.csproj");
    assert!(succeeded(&state), "{state:?}\n{}", output(&ide, tests));
    let mut results: Vec<(String, TestOutcome)> = ide
        .task_run(tests)
        .unwrap()
        .tests
        .iter()
        .map(|t| (t.result.name.clone(), t.result.outcome))
        .collect();
    // TRX order is the runner's, not the source's.
    results.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        results,
        [
            (
                "Shop.Tests.PricingTests.AddsVat".into(),
                TestOutcome::Passed
            ),
            ("Shop.Tests.PricingTests.Later".into(), TestOutcome::Skipped),
        ]
    );

    // A debug plan uses the assembly MSBuild reported.
    match ide.debug_launch_plan(build, "Shop.App", Vec::new()) {
        Ok(plan) => match plan.request {
            DebugRequest::Launch { program, .. } => assert_eq!(program, app.executable),
            other => panic!("{other:?}"),
        },
        Err(err) => assert!(err.contains("netcoredbg was not found"), "{err}"),
    }

    // Failures: a compiler error and a failing test.
    f.write("tests/Shop.Tests/PricingTests.cs", &pricing_tests("13"));
    let (tests, state) = run(&mut ide, "test:tests/Shop.Tests/Shop.Tests.csproj");
    assert!(
        matches!(state, RunState::Exited { success: false, .. }),
        "{state:?}"
    );
    let view = ide.task_run(tests).unwrap();
    let failed = view
        .tests
        .iter()
        .find(|t| t.result.outcome == TestOutcome::Failed)
        .unwrap_or_else(|| panic!("{:?}", view.tests));
    assert_eq!(failed.result.name, "Shop.Tests.PricingTests.AddsVat");
    assert!(
        failed
            .result
            .message
            .as_deref()
            .is_some_and(|m| m.contains("Expected: 13"))
    );
    assert_eq!(
        failed.location.as_deref(),
        Some(f.root.join("tests/Shop.Tests/PricingTests.cs").as_path())
    );

    f.write(
        "src/Shop.Core/Bad.cs",
        "namespace Shop.Core;\n\nclass Bad { int y = \"s\"; }\n",
    );
    let (build, state) = run(&mut ide, "build");
    assert!(
        matches!(state, RunState::Exited { success: false, .. }),
        "{state:?}"
    );
    let view = ide.task_run(build).unwrap();
    let errors: Vec<_> = view
        .problems
        .iter()
        .filter(|p| p.diagnostic.severity == TaskSeverity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "reported once: {errors:?}");
    assert!(
        errors[0].diagnostic.message.starts_with("CS0029:"),
        "{errors:?}"
    );
    assert_eq!(errors[0].diagnostic.line, 3);
    assert_eq!(
        errors[0].location.as_deref(),
        Some(f.root.join("src/Shop.Core/Bad.cs").as_path())
    );
}

#[test]
#[ignore = "requires the .NET SDK on PATH"]
fn sdk_mismatch_missing_sdk_and_untrusted_folders_never_run() {
    let f = fixture(true);
    let mut ide = ide(&f, false);
    discover(&mut ide);
    let build = task(&ide, "build");
    let err = ide.run_task(&build).unwrap_err();
    assert!(err.contains("trust") || err.contains("restricted"), "{err}");

    ide.set_workspace_trust(true).unwrap();
    // A global.json that no installed SDK satisfies.
    f.write(
        "global.json",
        r#"{ "sdk": { "version": "5.0.100", "rollForward": "disable" } }"#,
    );
    let err = ide.run_task(&build).unwrap_err();
    assert!(
        err.contains("asks for SDK 5.0.100 (rollForward disable)"),
        "{err}"
    );
    assert!(err.contains("never installs"), "{err}");
    fs::remove_file(f.root.join("global.json")).unwrap();

    // No `dotnet` on the task's PATH.
    let empty = f.dir.path().join("empty-bin");
    fs::create_dir_all(&empty).unwrap();
    let mut config = ide.task_config(&build).unwrap().clone();
    config.env.push(EnvOverride {
        name: "PATH".into(),
        value: empty.to_string_lossy().into_owned(),
        secret: false,
    });
    ide.update_task(config).unwrap();
    let err = ide.run_task(&build).unwrap_err();
    assert!(err.contains("not found on PATH"), "{err}");
    assert!(ide.task_runs().is_empty());
    assert!(!f.root.join("src/Shop.App/obj").exists());
}

fn poll_for(ide: &mut Ide, what: &str, mut done: impl FnMut(&mut Ide) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(300);
    while !done(ide) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        ide.poll(Instant::now());
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn caret(ide: &mut Ide, doc: DocumentId, line: usize, column: usize) -> usize {
    let offset = ide
        .document(doc)
        .unwrap()
        .text
        .position_to_char(TextPosition::new(line, column));
    ide.set_selection(doc, Selection::caret(offset));
    offset
}

#[test]
#[ignore = "requires the .NET SDK, csharp-ls on PATH and nuget.org"]
fn csharp_ls_serves_the_solution() {
    let f = fixture(true);
    f.write(
        "src/Shop.App/Program.cs",
        "using Shop.Core;\n\nvar total = Pricing.WithVat(10m);\nint wrong = \"text\";\nPricing.\nSystem.Console.WriteLine(total);\n",
    );
    let mut ide = ide(&f, true);
    discover(&mut ide);
    // The server loads restored projects.
    let (restore, state) = run(&mut ide, "restore");
    assert!(succeeded(&state), "{state:?}\n{}", output(&ide, restore));

    let program = ide
        .open_file(&f.root.join("src/Shop.App/Program.cs"))
        .unwrap();
    let pricing = ide
        .open_file(&f.root.join("src/Shop.Core/Pricing.cs"))
        .unwrap();
    poll_for(&mut ide, "the server", |ide| {
        if let SemanticStatus::Service {
            state: ServiceState::Failed { message },
            ..
        } = ide.language_status(program).semantic
        {
            panic!("csharp-ls failed to start: {message}");
        }
        [program, pricing].iter().all(|d| {
            matches!(
                ide.language_status(*d).semantic,
                SemanticStatus::Service {
                    state: ServiceState::Running,
                    ..
                }
            )
        })
    });
    assert_eq!(ide.service_root_of(program), Some(f.root.as_path()));
    assert_eq!(ide.services_spawned(), 1, "one server for the solution");

    poll_for(&mut ide, "diagnostics", |ide| {
        let doc = ide.document(program).unwrap();
        doc.diagnostics
            .iter()
            .any(|d| doc.text.char_to_position(d.range.start).line == 3)
    });

    let at = caret(&mut ide, program, 2, 22);
    poll_for(&mut ide, "hover", |ide| {
        let _ = ide.request_hover(program, at);
        for _ in 0..20 {
            ide.poll(Instant::now());
            std::thread::sleep(Duration::from_millis(50));
        }
        ide.hover().is_some_and(|h| h.text.contains("Adds 20% VAT"))
    });

    caret(&mut ide, program, 4, 8);
    poll_for(&mut ide, "completion", |ide| {
        let _ = ide.request_completion(program, CompletionTrigger::Invoked);
        for _ in 0..20 {
            ide.poll(Instant::now());
            std::thread::sleep(Duration::from_millis(50));
        }
        ide.completion()
            .is_some_and(|c| c.entries.iter().any(|e| e.label.starts_with("WithVat")))
    });
    ide.completion_close();

    caret(&mut ide, program, 2, 22);
    poll_for(&mut ide, "definition", |ide| {
        let _ = ide.goto_definition(program);
        let mut navigated = None;
        for _ in 0..40 {
            for event in ide.poll(Instant::now()) {
                if let IdeEvent::Navigate(doc) = event {
                    navigated = Some(doc);
                }
            }
            if navigated.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        navigated == Some(pricing)
            && ide
                .caret_display(pricing)
                .is_some_and(|(line, _)| line == 6)
    });
}
