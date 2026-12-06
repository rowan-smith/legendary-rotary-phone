//! The Python vertical slice against a real interpreter and Pyright:
//! static discovery, a virtual environment chosen by the user (made by the
//! test itself, never committed or created by Sorite), tasks run with that
//! interpreter (module, pytest with JUnit results, unittest), a missing
//! test runner, untrusted folders, and Pyright's diagnostics, hover,
//! completion and definition with the chosen interpreter.
//!
//! The tests need `python3` (with the `venv` module and pytest installed
//! for that interpreter) on PATH; the language-server test also needs
//! `pyright-langserver`. They are opt-in:
//! `cargo test -p ide-core --test python_real -- --ignored`. CI runs them
//! in the real-toolchains job.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use ide_core::config::ConfigPaths;
use ide_core::documents::DocumentId;
use ide_core::languages::lsp::ServiceState;
use ide_core::languages::lsp::semantic::CompletionTrigger;
use ide_core::languages::provider::{OutputStream, TargetKind, TaskSeverity, TestOutcome};
use ide_core::tasks::{RunId, RunState, TaskId};
use ide_core::text::{Selection, TextPosition};
use ide_core::{Ide, IdeEvent, IdeOptions, ProjectsState, SemanticStatus};

const PYPROJECT: &str = "[project]
name = \"shop\"
version = \"1.0\"
requires-python = \">=3.10\"
";

const PRICING: &str = "def with_vat(net: float) -> float:
    \"\"\"Adds 20% VAT to a net price.\"\"\"
    return net * 1.2
";

/// `envmarker` exists only in the test's virtual environment, so the
/// program (and Pyright) can tell which interpreter is in use.
const MAIN: &str = "import envmarker
from shop import pricing

print(f\"total={pricing.with_vat(10):.1f} env={envmarker.NAME}\")
";

fn tests_module(expected: &str) -> String {
    format!(
        "import unittest

from shop.pricing import with_vat


class PricingTests(unittest.TestCase):
    def test_adds_vat(self):
        self.assertEqual(round(with_vat(10), 1), {expected})

    @unittest.skip(\"later\")
    def test_later(self):
        pass
"
    )
}

struct Fixture {
    _dir: tempfile::TempDir,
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

/// A `src`-layout package `shop` with a `__main__`, and a tests folder.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("shop");
    fs::create_dir_all(&root).unwrap();
    let f = Fixture {
        root: ide_core::workspace::canonicalize(&root).unwrap(),
        config: dir.path().join("config"),
        _dir: dir,
    };
    f.write("pyproject.toml", PYPROJECT);
    f.write("src/shop/__init__.py", "");
    f.write("src/shop/pricing.py", PRICING);
    f.write("src/shop/__main__.py", MAIN);
    f.write("tests/test_pricing.py", &tests_module("12.0"));
    f
}

fn python3() -> &'static str {
    if cfg!(windows) { "python" } else { "python3" }
}

fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

/// Explicit test setup: `python3 -m venv` (seeing the base interpreter's
/// packages when `system` is set, which is where pytest is), plus the
/// `envmarker` module in the environment's own site-packages.
fn make_venv(f: &Fixture, name: &str, system: bool) -> PathBuf {
    let venv = f.root.join(name);
    let mut command = Command::new(python3());
    command.args(["-m", "venv", "--without-pip"]);
    if system {
        command.arg("--system-site-packages");
    }
    let status = command.arg(&venv).status().unwrap();
    assert!(status.success(), "python3 -m venv failed");
    let python = venv_python(&venv);
    let site = Command::new(&python)
        .args([
            "-c",
            "import sysconfig; print(sysconfig.get_paths()['purelib'])",
        ])
        .output()
        .unwrap();
    let site = PathBuf::from(String::from_utf8(site.stdout).unwrap().trim());
    fs::write(site.join("envmarker.py"), format!("NAME = {name:?}\n")).unwrap();
    python
}

fn ide(f: &Fixture, trusted: bool) -> Ide {
    let mut ide = Ide::new(IdeOptions::new(ConfigPaths::at(&f.config)));
    ide.open_workspace(&f.root).unwrap();
    if trusted {
        ide.set_workspace_trust(true).unwrap();
    }
    ide.request_projects().unwrap();
    wait(
        &mut ide,
        "project discovery",
        Duration::from_secs(30),
        |ide| matches!(ide.projects(), ProjectsState::Ready(_)),
    );
    ide
}

const PROJECT: &str = "axiom.python/project#.";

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
    wait(ide, suffix, Duration::from_secs(120), |ide| {
        !ide.task_run(run).unwrap().state.is_active()
    });
    (run, ide.task_run(run).unwrap().state)
}

fn succeeded(state: &RunState) -> bool {
    matches!(state, RunState::Exited { success: true, .. })
}

fn failed(state: &RunState) -> bool {
    matches!(state, RunState::Exited { success: false, .. })
}

fn output(ide: &Ide, run: RunId) -> String {
    format!(
        "{}\n{}",
        ide.task_output(run, OutputStream::Stdout).unwrap(),
        ide.task_output(run, OutputStream::Stderr).unwrap()
    )
}

fn results(ide: &Ide, run: RunId) -> Vec<(String, TestOutcome)> {
    let mut results: Vec<(String, TestOutcome)> = ide
        .task_run(run)
        .unwrap()
        .tests
        .iter()
        .map(|t| (t.result.name.clone(), t.result.outcome))
        .collect();
    results.sort_by(|a, b| a.0.cmp(&b.0));
    results
}

#[test]
#[ignore = "requires python3 with venv and pytest on PATH"]
fn the_chosen_interpreter_runs_the_package_and_its_tests() {
    let f = fixture();
    let python = make_venv(&f, ".venv", true);
    let mut ide = ide(&f, true);
    let ProjectsState::Ready(report) = ide.projects() else {
        unreachable!()
    };
    let project = report
        .projects
        .iter()
        .find(|p| p.id == PROJECT)
        .unwrap_or_else(|| panic!("{:?}", report.projects));
    let shape: Vec<(TargetKind, &str)> = project
        .targets
        .iter()
        .map(|t| (t.kind, t.name.as_str()))
        .collect();
    assert_eq!(
        shape,
        [
            (TargetKind::Package, "shop"),
            (TargetKind::Binary, "shop"),
            (TargetKind::Test, "tests"),
        ]
    );

    // Without a choice the interpreter on PATH runs, which lacks
    // `envmarker`: the traceback becomes a problem at the import.
    let (first, state) = run(&mut ide, "run:shop");
    assert!(failed(&state), "{state:?}\n{}", output(&ide, first));
    let view = ide.task_run(first).unwrap();
    let problem = view
        .problems
        .iter()
        .find(|p| p.diagnostic.severity == TaskSeverity::Error)
        .unwrap_or_else(|| panic!("{:?}\n{}", view.problems, output(&ide, first)));
    assert!(
        problem.diagnostic.message.contains("envmarker"),
        "{problem:?}"
    );
    assert_eq!(problem.diagnostic.line, 1);
    assert_eq!(
        problem.location.as_deref(),
        Some(f.root.join("src/shop/__main__.py").as_path())
    );

    // The environment is offered without running it, then chosen.
    let candidates = ide.toolchain_candidates(PROJECT);
    let offered = candidates
        .iter()
        .find(|c| c.path == python)
        .unwrap_or_else(|| panic!("{candidates:?}"));
    assert!(offered.label.starts_with(".venv (Python 3."), "{offered:?}");
    assert!(offered.problem.is_none());
    ide.select_toolchain(PROJECT, Some(&python)).unwrap();

    let (main, state) = run(&mut ide, "run:shop");
    assert!(succeeded(&state), "{state:?}\n{}", output(&ide, main));
    assert!(
        output(&ide, main).contains("total=12.0 env=.venv"),
        "{}",
        output(&ide, main)
    );

    let (pytest, state) = run(&mut ide, "test:pytest");
    assert!(succeeded(&state), "{state:?}\n{}", output(&ide, pytest));
    assert_eq!(
        results(&ide, pytest),
        [
            (
                "tests.test_pricing.PricingTests.test_adds_vat".into(),
                TestOutcome::Passed
            ),
            (
                "tests.test_pricing.PricingTests.test_later".into(),
                TestOutcome::Skipped
            ),
        ]
    );

    let (unittest, state) = run(&mut ide, "test:unittest");
    assert!(succeeded(&state), "{state:?}\n{}", output(&ide, unittest));
    assert_eq!(
        results(&ide, unittest),
        [
            (
                "test_pricing.PricingTests.test_adds_vat".into(),
                TestOutcome::Passed
            ),
            (
                "test_pricing.PricingTests.test_later".into(),
                TestOutcome::Skipped
            ),
        ]
    );

    // A failing test, through both runners.
    f.write("tests/test_pricing.py", &tests_module("13.0"));
    for runner in ["test:pytest", "test:unittest"] {
        let (run_id, state) = run(&mut ide, runner);
        assert!(failed(&state), "{runner}: {state:?}");
        let view = ide.task_run(run_id).unwrap();
        let failure = view
            .tests
            .iter()
            .find(|t| t.result.outcome == TestOutcome::Failed)
            .unwrap_or_else(|| panic!("{runner}: {:?}\n{}", view.tests, output(&ide, run_id)));
        assert!(
            failure
                .result
                .name
                .ends_with("test_pricing.PricingTests.test_adds_vat"),
            "{runner}: {failure:?}"
        );
        assert!(
            failure
                .result
                .message
                .as_deref()
                .is_some_and(|m| m.contains("13.0")),
            "{runner}: {failure:?}"
        );
        assert_eq!(
            failure
                .location
                .as_deref()
                .map(|p| p.ends_with("tests/test_pricing.py")),
            Some(true),
            "{runner}: {failure:?}"
        );
        assert_eq!(
            failure.result.location.as_ref().map(|(_, line)| *line),
            Some(8),
            "{runner}: {failure:?}"
        );
    }
    // Nothing was written into the project by running it.
    assert!(!f.root.join(".pytest_cache").exists());
    assert!(!f.root.join("src/shop/__pycache__").exists());
}

#[test]
#[ignore = "requires python3 with venv on PATH"]
fn a_missing_runner_and_untrusted_folders_get_guidance_and_never_run() {
    let f = fixture();
    // No access to the base interpreter's packages: pytest is missing.
    let python = make_venv(&f, "venv", false);

    let mut ide = ide(&f, false);
    ide.select_toolchain(PROJECT, Some(&python)).unwrap();
    let pytest = task(&ide, "test:pytest");
    let err = ide.run_task(&pytest).unwrap_err();
    assert!(err.contains("trust") || err.contains("restricted"), "{err}");
    assert!(ide.task_runs().is_empty());

    ide.set_workspace_trust(true).unwrap();
    let (run_id, state) = run(&mut ide, "test:pytest");
    assert!(failed(&state), "{state:?}");
    let view = ide.task_run(run_id).unwrap();
    assert!(view.tests.is_empty(), "no results are invented");
    assert!(
        view.problems
            .iter()
            .any(|p| p.diagnostic.message.contains("pytest is not installed")
                && p.diagnostic.message.contains("never installs")),
        "{:?}\n{}",
        view.problems,
        output(&ide, run_id)
    );
    // Nothing was installed into the environment.
    assert!(
        !Command::new(&python)
            .args(["-c", "import pytest"])
            .status()
            .unwrap()
            .success()
    );
    // The debug plan names debugpy as missing instead of installing it.
    let err = ide
        .debug_launch_plan_for_program(PROJECT, &f.root.join("src/shop/__main__.py"), Vec::new())
        .unwrap_err();
    assert!(err.contains("debugpy is not installed"), "{err}");
}

fn poll_for(ide: &mut Ide, what: &str, mut done: impl FnMut(&mut Ide) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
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

fn diagnostics_on(ide: &Ide, doc: DocumentId, line: usize) -> Vec<String> {
    let doc = ide.document(doc).unwrap();
    doc.diagnostics
        .iter()
        .filter(|d| doc.text.char_to_position(d.range.start).line == line)
        .map(|d| d.message.clone())
        .collect()
}

#[test]
#[ignore = "requires python3 with venv and pyright-langserver on PATH"]
fn pyright_follows_the_chosen_interpreter() {
    let f = fixture();
    f.write(
        "src/shop/__main__.py",
        "import envmarker\nfrom shop import pricing\n\ntotal: int = \"text\"\npricing.\nprint(pricing.with_vat(10), envmarker.NAME)\n",
    );
    let python = make_venv(&f, ".venv", true);
    let mut ide = ide(&f, true);
    let main = ide.open_file(&f.root.join("src/shop/__main__.py")).unwrap();
    let pricing = ide.open_file(&f.root.join("src/shop/pricing.py")).unwrap();
    poll_for(&mut ide, "the server", |ide| {
        if let SemanticStatus::Service {
            state: ServiceState::Failed { message },
            ..
        } = ide.language_status(main).semantic
        {
            panic!("pyright failed to start: {message}");
        }
        [main, pricing].iter().all(|d| {
            matches!(
                ide.language_status(*d).semantic,
                SemanticStatus::Service {
                    state: ServiceState::Running,
                    ..
                }
            )
        })
    });
    assert_eq!(ide.service_root_of(main), Some(f.root.as_path()));

    // Diagnostics: the type error, and `envmarker` unresolved with the
    // interpreter on PATH.
    poll_for(&mut ide, "diagnostics", |ide| {
        !diagnostics_on(ide, main, 3).is_empty() && !diagnostics_on(ide, main, 0).is_empty()
    });
    assert!(
        diagnostics_on(&ide, main, 0)
            .iter()
            .any(|m| m.contains("envmarker")),
        "{:?}",
        diagnostics_on(&ide, main, 0)
    );

    // Choosing the environment restarts Pyright with it: the import
    // resolves.
    let spawned = ide.services_spawned();
    ide.select_toolchain(PROJECT, Some(&python)).unwrap();
    poll_for(&mut ide, "the import to resolve", |ide| {
        ide.services_spawned() > spawned
            && matches!(
                ide.language_status(main).semantic,
                SemanticStatus::Service {
                    state: ServiceState::Running,
                    ..
                }
            )
            && diagnostics_on(ide, main, 0).is_empty()
            && !diagnostics_on(ide, main, 3).is_empty()
    });

    let at = caret(&mut ide, main, 5, 16);
    poll_for(&mut ide, "hover", |ide| {
        let _ = ide.request_hover(main, at);
        for _ in 0..20 {
            ide.poll(Instant::now());
            std::thread::sleep(Duration::from_millis(50));
        }
        ide.hover().is_some_and(|h| h.text.contains("Adds 20% VAT"))
    });

    caret(&mut ide, main, 4, 8);
    poll_for(&mut ide, "completion", |ide| {
        let _ = ide.request_completion(main, CompletionTrigger::Invoked);
        for _ in 0..20 {
            ide.poll(Instant::now());
            std::thread::sleep(Duration::from_millis(50));
        }
        ide.completion()
            .is_some_and(|c| c.entries.iter().any(|e| e.label == "with_vat"))
    });
    ide.completion_close();

    caret(&mut ide, main, 5, 16);
    poll_for(&mut ide, "definition", |ide| {
        let _ = ide.goto_definition(main);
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
                .is_some_and(|(line, _)| line == 1)
    });
}
