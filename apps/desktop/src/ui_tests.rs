//! Headless tests of the real application: the full `AxiomApp` runs in an
//! egui test harness and is driven like a user would, through clicks,
//! keystrokes and accessibility (AccessKit) nodes. No window or GPU is
//! needed.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Key, Modifiers};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

use super::{AxiomApp, Dialog};
use crate::Args;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    config: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = ide_core::workspace::canonicalize(dir.path()).unwrap();
    let root = base.join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {\n    old();\n}\n").unwrap();
    fs::write(root.join("src/util.rs"), "pub fn old() {}\n").unwrap();
    fs::write(root.join("notes.md"), "# Notes\n").unwrap();
    Fixture {
        config: base.join("config"),
        root,
        _dir: dir,
    }
}

fn launch(f: &Fixture) -> Harness<'static, AxiomApp> {
    let args = Args {
        path: Some(f.root.clone()),
        config: Some(f.config.clone()),
        ..Args::default()
    };
    Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .build_eframe(move |cc| AxiomApp::new(cc, args, Instant::now()))
}

/// Run frames until `done` holds; background work runs on real threads.
fn wait_until(h: &mut Harness<'static, AxiomApp>, what: &str, done: impl Fn(&AxiomApp) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        h.step();
        if done(h.state()) {
            h.step();
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A workspace-relative path as the UI shows it on this platform.
fn native(path: &str) -> String {
    path.replace('/', std::path::MAIN_SEPARATOR_STR)
}

fn frames(h: &mut Harness<'static, AxiomApp>, n: usize) {
    for _ in 0..n {
        h.step();
    }
}

fn active_text(app: &AxiomApp) -> String {
    app.active
        .and_then(|d| app.ide.document(d))
        .map(|d| d.text.text())
        .unwrap_or_default()
}

fn active_path(app: &AxiomApp) -> Option<PathBuf> {
    app.active
        .and_then(|d| app.ide.document(d))
        .map(|d| d.path.clone())
}

fn open_from_explorer(h: &mut Harness<'static, AxiomApp>, f: &Fixture, rel: &str) {
    let name = Path::new(rel)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let target = f.root.join(rel);
    // Expand `src` first if needed.
    if rel.contains('/') && h.query_by_label_contains(&name).is_none() {
        h.get_by_label_contains("+ src").click();
        wait_until(h, "src to list", |_| true);
        frames(h, 5);
    }
    wait_until(h, "the explorer row", |_| true);
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.query_by_label_contains(&name).is_none() {
        assert!(Instant::now() < deadline, "no explorer row for {name}");
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
    h.get_by_label_contains(&name).click();
    wait_until(h, "the file to open", |app| {
        active_path(app).as_deref() == Some(&target)
    });
}

#[test]
fn editing_workflows_through_the_real_ui() {
    let f = fixture();
    let mut h = launch(&f);
    wait_until(&mut h, "the folder to open", |app| {
        app.ide.workspace().is_some()
    });
    open_from_explorer(&mut h, &f, "src/main.rs");

    // Type into the editor: auto-closing brackets, one-step undo.
    h.get_by_label("Editor: main.rs").click();
    h.step();
    // Brackets close only before whitespace, a closer or the end of the file.
    h.key_press_modifiers(Modifiers::COMMAND, Key::End);
    h.step();
    h.get_by_label("Editor: main.rs").type_text("x");
    h.step();
    h.get_by_label("Editor: main.rs").type_text("(");
    h.step();
    assert!(
        active_text(h.state()).ends_with("}\nx()"),
        "{}",
        active_text(h.state())
    );
    h.key_press(Key::Backspace);
    h.step();
    assert!(
        active_text(h.state()).ends_with("}\nx"),
        "pair removed together"
    );
    h.key_press(Key::Backspace);
    h.step();
    assert_eq!(active_text(h.state()), "fn main() {\n    old();\n}\n");

    // Find (Ctrl+F) selects the match; replace all (Ctrl+H) edits it.
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    frames(&mut h, 2);
    h.get_by_label("Find").type_text("old");
    h.step();
    h.key_press(Key::Enter);
    frames(&mut h, 2);
    {
        let app = h.state();
        let doc = app.ide.document(app.active.unwrap()).unwrap();
        assert_eq!(doc.text.slice_to_string(doc.selection.range()), "old");
    }
    h.key_press_modifiers(Modifiers::COMMAND, Key::H);
    frames(&mut h, 2);
    h.get_by_label("Replace with").click();
    h.step();
    h.get_by_label("Replace with").type_text("new");
    h.step();
    h.get_by_label("Replace All").click();
    frames(&mut h, 2);
    assert_eq!(active_text(h.state()), "fn main() {\n    new();\n}\n");
    assert!(
        fs::read_to_string(f.root.join("src/main.rs"))
            .unwrap()
            .contains("old"),
        "not saved automatically"
    );
    h.get_by_label("Find").click();
    h.step();
    h.key_press(Key::Escape);
    frames(&mut h, 2);
    assert!(!h.state().find.open);

    // Go to line (Ctrl+G).
    h.key_press_modifiers(Modifiers::COMMAND, Key::G);
    frames(&mut h, 2);
    h.event(egui::Event::Text("3".into()));
    h.step();
    h.key_press(Key::Enter);
    frames(&mut h, 2);
    {
        let app = h.state();
        let doc = app.ide.document(app.active.unwrap()).unwrap();
        assert_eq!(doc.text.char_to_position(doc.selection.head).line, 2);
    }

    // Quick open (Ctrl+P) with the keyboard only.
    h.key_press_modifiers(Modifiers::COMMAND, Key::P);
    frames(&mut h, 2);
    wait_until(&mut h, "the file list", |app| {
        !app.ide.quick_open("", 1).is_empty()
    });
    h.event(egui::Event::Text("notes".into()));
    frames(&mut h, 2);
    h.key_press(Key::Enter);
    let notes = f.root.join("notes.md");
    wait_until(&mut h, "notes.md to open", |app| {
        active_path(app).as_deref() == Some(&notes)
    });

    // Command palette: arrow keys and Enter run a command.
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::P);
    frames(&mut h, 2);
    h.event(egui::Event::Text("go to line".into()));
    frames(&mut h, 2);
    h.key_press(Key::Enter);
    frames(&mut h, 2);
    assert!(matches!(h.state().dialog, Some(Dialog::GoToLine { .. })));
    h.key_press(Key::Escape);
    frames(&mut h, 2);
    assert!(h.state().dialog.is_none());

    // Explorer context menu on a folder: create a file in it; it opens.
    h.get_by_label("− src").click_secondary();
    frames(&mut h, 2);
    h.get_by_label("New File…").click();
    frames(&mut h, 2);
    h.event(egui::Event::Text("lib.rs".into()));
    h.step();
    h.key_press(Key::Enter);
    let lib = f.root.join("src/lib.rs");
    wait_until(&mut h, "lib.rs to be created and opened", |app| {
        active_path(app).as_deref() == Some(&lib)
    });
    assert!(lib.is_file());
}

#[test]
fn replace_in_files_is_reviewed_before_buffers_change() {
    let f = fixture();
    let mut h = launch(&f);
    wait_until(&mut h, "the folder to open", |app| {
        app.ide.workspace().is_some()
    });
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::F);
    frames(&mut h, 2);
    h.get_by_label("Search in files").type_text("old");
    h.step();
    h.get_by_label("Replace with").click();
    h.step();
    h.get_by_label("Replace with").type_text("fresh");
    h.step();
    h.get_by_label("Search in files").click();
    frames(&mut h, 2);
    h.key_press(Key::Enter);
    wait_until(
        &mut h,
        "search results",
        |app| matches!(app.ide.search_state(), ide_core::search::SearchState::Done(r) if r.hits.len() == 2),
    );
    h.get_by_label("Replace All…").click();
    frames(&mut h, 2);
    assert!(matches!(h.state().dialog, Some(Dialog::Review(_))));
    // Reject the change to util.rs, accept main.rs.
    h.get(
        egui_kittest::kittest::by()
            .label(native("src/util.rs").as_str())
            .role(egui::accesskit::Role::CheckBox),
    )
    .click();
    frames(&mut h, 2);
    h.get_by_label("Apply selected").click();
    frames(&mut h, 3);
    let app = h.state();
    let main = f.root.join("src/main.rs");
    let doc = app
        .ide
        .documents()
        .find(|d| d.path == main)
        .expect("opened by the change");
    assert_eq!(doc.text.text(), "fn main() {\n    fresh();\n}\n");
    assert!(doc.is_dirty(), "applied to the buffer, not saved");
    assert!(
        !app.ide.documents().any(|d| d.path.ends_with("util.rs")),
        "the rejected file was not touched"
    );
    assert_eq!(
        fs::read_to_string(&main).unwrap(),
        "fn main() {\n    old();\n}\n"
    );
}

#[test]
fn unsaved_changes_are_offered_after_a_crash() {
    let f = fixture();
    {
        use ide_core::config::ConfigPaths;
        use ide_core::{Ide, IdeOptions};
        let mut ide = Ide::new(IdeOptions::new(ConfigPaths::at(&f.config)));
        ide.open_workspace(&f.root).unwrap();
        let doc = ide.open_file(&f.root.join("notes.md")).unwrap();
        ide.edit(doc, ide_core::text::EditCommand::Type("lost? ".into()));
        let deadline = Instant::now() + Duration::from_secs(10);
        // A record is published by one rename, so once it exists the
        // snapshot is complete.
        let complete = || {
            fs::read_dir(f.config.join("recovery")).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|e| e.path().extension().is_some_and(|x| x == "rec"))
            })
        };
        while !complete() {
            ide.poll(Instant::now());
            ide.wait_for_background(Duration::from_millis(50));
            assert!(Instant::now() < deadline, "no snapshot written");
        }
        ide.abandon_for_tests(); // crash: no clean-up
    }
    let mut h = launch(&f);
    wait_until(&mut h, "the recovery prompt", |app| {
        matches!(app.dialog, Some(Dialog::Recovery))
    });
    h.get_by_label("Recover").click();
    let notes = f.root.join("notes.md");
    wait_until(&mut h, "the recovered buffer", |app| {
        active_path(app).as_deref() == Some(&notes)
    });
    assert_eq!(active_text(h.state()), "lost? # Notes\n");
    assert_eq!(fs::read_to_string(&notes).unwrap(), "# Notes\n");
}

/// Path of the deterministic fake language server, building it if needed.
fn fake_server() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    let path = dir.join(format!("ide-fake-lsp{}", std::env::consts::EXE_SUFFIX));
    if !path.exists() {
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "-p", "ide-languages", "--bin", "ide-fake-lsp"])
            .status()
            .unwrap();
        assert!(status.success());
    }
    path
}

fn caret(app: &AxiomApp) -> (usize, usize) {
    let doc = app.ide.document(app.active.unwrap()).unwrap();
    let p = doc.text.char_to_position(doc.selection.head);
    (p.line, p.column)
}

#[test]
fn semantic_features_through_the_real_ui() {
    let f = fixture();
    fs::write(
        f.root.join("src/main.rs"),
        "fn helper(a: i32) {}\nfn main() {\n    hel\n    let x = ERROR;\n}\n",
    )
    .unwrap();
    let args = Args {
        path: Some(f.root.clone()),
        config: Some(f.config.clone()),
        language_servers: vec![(
            ide_core::languages::LanguageId::new("rust"),
            Some(ide_core::languages::lsp::ServerConfig {
                id: "fake-lsp".into(),
                command: fake_server(),
                args: vec!["--semantic".into()],
                settings: None,
            }),
        )],
        ..Args::default()
    };
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .build_eframe(move |cc| AxiomApp::new(cc, args, Instant::now()));
    wait_until(&mut h, "the folder to open", |app| {
        app.ide.workspace().is_some()
    });
    h.state_mut().ide.set_workspace_trust(true).unwrap();
    open_from_explorer(&mut h, &f, "src/main.rs");
    wait_until(&mut h, "the language server", |app| {
        matches!(
            app.ide.language_status(app.active.unwrap()).semantic,
            ide_core::SemanticStatus::Service {
                state: ide_core::languages::lsp::ServiceState::Running,
                ..
            }
        )
    });

    // Caret after "    hel" using the keyboard only.
    h.get_by_label("Editor: main.rs").click();
    h.step();
    h.key_press_modifiers(Modifiers::COMMAND, Key::Home);
    h.key_press(Key::ArrowDown);
    h.key_press(Key::ArrowDown);
    h.key_press(Key::End);
    h.step();
    assert_eq!(caret(h.state()), (2, 7));

    // Ctrl+Space opens the popup; typing keeps filtering it.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Space);
    wait_until(&mut h, "suggestions", |app| {
        app.ide.completion().is_some_and(|c| !c.loading)
    });
    h.get_by_label("helper");
    h.get_by_label("Editor: main.rs").type_text("p");
    frames(&mut h, 2);
    assert!(
        h.state().ide.completion().is_some(),
        "still open while typing"
    );
    // Arrow keys move in the list, not the caret.
    h.key_press(Key::ArrowDown);
    h.key_press(Key::ArrowUp);
    h.step();
    assert_eq!(caret(h.state()), (2, 8));
    assert_eq!(h.state().ide.completion().unwrap().selected, 0);
    // Enter accepts (after resolving) as one undo step.
    h.key_press(Key::Enter);
    wait_until(&mut h, "the completion", |app| {
        active_text(app).contains("    helper\n")
    });
    assert_eq!(caret(h.state()), (2, 10));
    assert!(h.state().ide.completion().is_none());
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    h.step();
    assert!(
        active_text(h.state()).contains("    help\n"),
        "{}",
        active_text(h.state())
    );

    // Escape closes the popup and leaves the text alone.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Space);
    wait_until(&mut h, "suggestions", |app| {
        app.ide.completion().is_some_and(|c| !c.loading)
    });
    h.key_press(Key::Escape);
    h.step();
    assert!(h.state().ide.completion().is_none());
    assert!(active_text(h.state()).contains("    help\n"));

    // Signature help appears above the call after "(".
    h.get_by_label("Editor: main.rs").type_text("e");
    h.get_by_label("Editor: main.rs").type_text("r");
    // Typing a word opens the list by itself after a pause; Escape closes
    // it and keeps the keyboard in the editor.
    wait_until(&mut h, "automatic suggestions", |app| {
        app.ide.completion().is_some_and(|c| !c.loading)
    });
    h.key_press(Key::Escape);
    h.step();
    assert!(h.state().ide.completion().is_none());
    h.get_by_label("Editor: main.rs").type_text("(");
    wait_until(&mut h, "signature help", |app| {
        app.ide.signature_help().is_some()
    });
    h.get_by_label_contains("fn helper(");
    h.key_press(Key::Escape);
    h.step();
    assert!(h.state().ide.signature_help().is_none());

    // Problems panel: grouped by file; a click goes to the position.
    wait_until(&mut h, "the diagnostic", |app| {
        !app.ide.problems().is_empty()
    });
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::M);
    frames(&mut h, 2);
    h.get_by_label_contains(&format!("{} (1)", native("src/main.rs")));
    h.get_by_label_contains("fake error").click();
    frames(&mut h, 2);
    assert_eq!(caret(h.state()), (3, 12));

    // Quick fix: choose the preferred action, review, apply.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Period);
    wait_until(&mut h, "code actions", |app| {
        matches!(app.dialog, Some(Dialog::CodeActions(_)))
    });
    h.get_by_label_contains("unavailable: runs a server command");
    h.key_press(Key::Enter);
    wait_until(&mut h, "the review", |app| {
        matches!(app.dialog, Some(Dialog::Review(_)))
    });
    h.get_by_label("Apply selected").click();
    frames(&mut h, 2);
    assert!(active_text(h.state()).contains("let x = OK;"));
    assert!(
        h.state()
            .ide
            .document(h.state().active.unwrap())
            .unwrap()
            .is_dirty()
    );
}

/// Path of the deterministic child process used for task tests.
fn fake_proc() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    let path = dir.join(format!("ide-fake-proc{}", std::env::consts::EXE_SUFFIX));
    if !path.exists() {
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "-p", "ide-process", "--bin", "ide-fake-proc"])
            .status()
            .unwrap();
        assert!(status.success());
    }
    path
}

fn run_state(app: &AxiomApp) -> Option<ide_core::tasks::RunState> {
    app.ide.task_runs().last().map(|r| r.state.clone())
}

#[test]
fn the_tasks_panel_shows_provider_tasks_and_their_toolchain() {
    let f = fixture();
    fs::write(
        f.root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let mut h = launch(&f);
    h.state_mut().ide.set_workspace_trust(true).unwrap();
    h.state_mut().ide.request_projects().unwrap();
    wait_until(&mut h, "Cargo tasks", |app| {
        app.ide
            .task_configs()
            .iter()
            .any(|c| c.id.0.ends_with("#build"))
    });
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::U);
    frames(&mut h, 2);
    // `cargo` runs these tests, so it is on PATH; nothing is run to find it.
    h.get_by_label_contains("Toolchain: cargo");
    h.get_by_label("Start");
}

#[test]
fn a_python_interpreter_is_chosen_from_the_tasks_panel() {
    let f = fixture();
    fs::write(
        f.root.join("pyproject.toml"),
        "[project]\nname = \"demo\"\nversion = \"1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(f.root.join("tests")).unwrap();
    fs::write(
        f.root.join("tests/test_demo.py"),
        "def test_ok():\n    pass\n",
    )
    .unwrap();
    // An environment laid out as `python -m venv` makes it; never run here.
    let venv = f.root.join(".venv");
    let base = f.config.parent().unwrap().join("base-python");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(&venv).unwrap();
    fs::write(
        venv.join("pyvenv.cfg"),
        format!("home = {}\nversion = 3.13.1\n", base.display()),
    )
    .unwrap();
    let python = if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    };
    fs::create_dir_all(python.parent().unwrap()).unwrap();
    fs::write(&python, "").unwrap();

    let mut h = launch(&f);
    h.state_mut().ide.request_projects().unwrap();
    wait_until(&mut h, "Python tasks", |app| {
        app.ide
            .task_configs()
            .iter()
            .any(|c| c.id.0.ends_with("#test:pytest"))
    });
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::U);
    frames(&mut h, 2);
    h.get_by_label_contains("A .venv environment is in the project");
    h.get_by_label("Use:").click();
    frames(&mut h, 2);
    h.get_by_label(".venv (Python 3.13.1)").click();
    frames(&mut h, 3);
    let project = "axiom.python/project#.";
    assert_eq!(
        h.state().ide.selected_toolchain(project),
        Some(python.as_path())
    );
    h.get_by_label_contains("Toolchain: python 3.13.1 (selected environment)");

    // Back to the interpreter on PATH.
    h.get_by_label("Use:").click();
    frames(&mut h, 2);
    h.get_by_label("Default (from PATH)").click();
    frames(&mut h, 3);
    assert_eq!(h.state().ide.selected_toolchain(project), None);
}

fn fake_adapter() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    let path = dir.join(format!("ide-fake-dap{}", std::env::consts::EXE_SUFFIX));
    if !path.exists() {
        let status = std::process::Command::new(env!("CARGO"))
            .args(["build", "-p", "ide-debug", "--bin", "ide-fake-dap"])
            .status()
            .unwrap();
        assert!(status.success());
    }
    path
}

#[test]
fn debugging_through_the_debug_panel_and_gutter() {
    use ide_core::debug::SessionState;
    use ide_core::languages::provider::{DebugRequest, Invocation, LaunchPlan};
    let f = fixture();
    let program = f.root.join("notes.md");
    fs::write(&program, "a = 1\nb = 2\nc = 3\n").unwrap();
    let mut h = launch(&f);
    h.state_mut().ide.set_workspace_trust(true).unwrap();
    h.state_mut().open_path(&program);
    wait_until(&mut h, "the file", |app| app.active.is_some());
    // F9 sets a breakpoint on the caret's line (line 1).
    h.key_press(Key::F9);
    frames(&mut h, 2);
    assert_eq!(
        h.state()
            .ide
            .breakpoints()
            .get(&program)
            .map(|l| l.iter().copied().collect::<Vec<_>>()),
        Some(vec![1])
    );
    h.key_press(Key::F9);
    frames(&mut h, 1);
    assert!(h.state().ide.breakpoints().is_empty());
    h.state_mut().ide.toggle_breakpoint(&program, 2).unwrap();

    let plan = LaunchPlan {
        adapter: Invocation {
            program: fake_adapter(),
            args: Vec::new(),
            cwd: f.root.clone(),
            env: Default::default(),
        },
        adapter_id: "fake".into(),
        request: DebugRequest::Launch {
            program: program.clone(),
            args: Vec::new(),
        },
        arguments: serde_json::json!({ "program": program }),
        cwd: f.root.clone(),
        locals_without_side_effects: false,
    };
    h.state_mut().ide.start_debugging(plan, "notes").unwrap();
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::D);
    wait_until(&mut h, "the stop", |app| {
        app.ide.debug_position().is_some_and(|(_, line)| line == 2)
            && app
                .ide
                .debug_session()
                .is_some_and(|s| !s.scopes().is_empty())
    });
    frames(&mut h, 2);
    h.get_by_label_contains("notes: paused (breakpoint)");
    h.get_by_label_contains("main  notes.md:2");
    // Variables are fetched when a scope is opened.
    h.get_by_label("Locals").click();
    wait_until(&mut h, "locals", |app| {
        app.ide.debug_session().is_some_and(|s| {
            matches!(
                s.children(100),
                Some(ide_core::debug::Children::Loaded { .. })
            )
        })
    });
    frames(&mut h, 2);
    h.get_by_label_contains("line = 2: int");
    // A watch is evaluated only when asked.
    h.get_by_label("Watch expression").click();
    frames(&mut h, 1);
    h.event(egui::Event::Text("line".into()));
    h.get_by_label("Add").click();
    frames(&mut h, 2);
    h.get_by_label_contains("line = not evaluated");
    h.get_by_label("Evaluate").click();
    wait_until(&mut h, "the watch", |app| {
        app.ide.debug_session().is_some_and(|s| {
            matches!(&s.watches()[0].result, ide_core::debug::WatchResult::Value { value, .. } if value == "2")
        })
    });
    // Step with F10, then run to the end with the toolbar.
    h.key_press(Key::F10);
    wait_until(&mut h, "the step", |app| {
        app.ide.debug_position().is_some_and(|(_, line)| line == 3)
    });
    h.get_by_label("Continue").click();
    wait_until(&mut h, "the end", |app| {
        app.ide
            .debug_session()
            .is_some_and(|s| *s.state() == SessionState::Ended)
    });
    frames(&mut h, 2);
    h.get_by_label_contains("exit code 0");
    h.get_by_label("Start Debugging");
}

#[test]
fn a_prediction_is_shown_while_paused_and_hidden_on_resume() {
    use ide_core::languages::provider::{DebugRequest, Invocation, LaunchPlan};
    use ide_core::prediction::PredictionView;
    let f = fixture();
    let program = f.root.join("main.py");
    fs::write(
        &program,
        "x = 1\ny = line * 10\nif y > 20:\n    z = y // 0\nelse:\n    z = y\nprint(z)\n",
    )
    .unwrap();
    let mut h = launch(&f);
    h.state_mut().ide.set_workspace_trust(true).unwrap();
    h.state_mut().open_path(&program);
    wait_until(&mut h, "the file", |app| app.active.is_some());
    h.state_mut().ide.toggle_breakpoint(&program, 2).unwrap();
    // The fake adapter reports one local, `line`, as debugpy would.
    let plan = LaunchPlan {
        adapter: Invocation {
            program: fake_adapter(),
            args: Vec::new(),
            cwd: f.root.clone(),
            env: Default::default(),
        },
        adapter_id: "debugpy".into(),
        request: DebugRequest::Launch {
            program: program.clone(),
            args: Vec::new(),
        },
        arguments: serde_json::json!({ "program": program }),
        cwd: f.root.clone(),
        locals_without_side_effects: true,
    };
    h.state_mut().ide.start_debugging(plan, "main").unwrap();
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::D);
    wait_until(&mut h, "the prediction", |app| {
        matches!(app.ide.prediction(), PredictionView::Ready { .. })
    });
    // Drawn in the editor (notes, struck-through branch, gutter marks)
    // and summarised in the panel.
    frames(&mut h, 3);
    h.get_by_label("Prediction: next line 3; prediction stops at line 7: calls are not followed.");
    // Turning it off hides it.
    h.get_by_label("Predict next steps").click();
    frames(&mut h, 3);
    h.get_by_label("Prediction is off.");
    assert_eq!(*h.state().ide.prediction(), PredictionView::Off);
    h.get_by_label("Predict next steps").click();
    wait_until(&mut h, "the prediction again", |app| {
        matches!(app.ide.prediction(), PredictionView::Ready { .. })
    });
    // Stepping hides it before the next stop is predicted.
    h.key_press(Key::F10);
    frames(&mut h, 1);
    assert!(!matches!(
        h.state().ide.prediction(),
        PredictionView::Ready { result, .. } if result.path.first() == Some(&2)
    ));
    wait_until(
        &mut h,
        "the next prediction",
        |app| matches!(app.ide.prediction(), PredictionView::Ready { result, .. } if result.path.first() == Some(&3)),
    );
    frames(&mut h, 2);
    h.get_by_label_contains("prediction stops at line 3");
    h.get_by_label("Stop").click();
    frames(&mut h, 2);
}

#[test]
fn tasks_run_from_the_keyboard_with_separate_output_and_cancel() {
    let f = fixture();
    let mut h = launch(&f);
    h.state_mut().ide.set_workspace_trust(true).unwrap();
    h.step();

    // Tasks panel: empty, with a way to add a command.
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::U);
    frames(&mut h, 2);
    h.get_by_label_contains("No tasks yet");
    h.get_by_label("+ Command…").click();
    frames(&mut h, 2);
    use egui::accesskit::Role;
    use egui_kittest::kittest::by;
    let fill = |h: &mut Harness<'static, AxiomApp>, label: &str, role: Role, text: &str| {
        h.get(by().label(label).role(role)).click();
        frames(h, 2);
        h.event(egui::Event::Text(text.into()));
        frames(h, 1);
    };
    fill(&mut h, "Name:", Role::TextInput, "Say hello");
    fill(
        &mut h,
        "Program:",
        Role::TextInput,
        &fake_proc().to_string_lossy(),
    );
    let args = "Arguments\n(one per line):";
    fill(&mut h, args, Role::MultilineTextInput, "script");
    for line in ["out:hello from task", "err:oops on stderr", "exit:2"] {
        h.key_press(Key::Enter);
        h.event(egui::Event::Text(line.into()));
        h.step();
    }
    frames(&mut h, 2);
    h.get_by_label("Save").click();
    frames(&mut h, 2);
    if let Some(Dialog::TaskEditor(d)) = &h.state().dialog {
        panic!("not saved: {d:?}");
    }
    assert!(h.state().dialog.is_none(), "saved");
    let config = h.state().ide.task_configs()[0].clone();
    let ide_core::tasks::TaskCommand::Custom { args, .. } = &config.command else {
        panic!()
    };
    assert_eq!(
        args,
        &[
            "script",
            "out:hello from task",
            "err:oops on stderr",
            "exit:2"
        ]
    );

    // Run it from the command palette with the keyboard only.
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::P);
    frames(&mut h, 2);
    h.event(egui::Event::Text("run task".into()));
    frames(&mut h, 2);
    h.key_press(Key::Enter);
    frames(&mut h, 2);
    assert!(matches!(h.state().dialog, Some(Dialog::RunTask(_))));
    h.key_press(Key::Enter);
    wait_until(&mut h, "the task to finish", |app| {
        run_state(app).is_some_and(|s| !s.is_active())
    });
    h.get_by_label_contains("Say hello: failed (exit code 2)");
    h.get_by_label_contains("hello from task");
    assert!(
        h.query_by_label_contains("oops").is_none(),
        "stderr is separate"
    );
    h.get_by_label("Errors").click();
    frames(&mut h, 2);
    h.get_by_label_contains("oops on stderr");
    assert!(h.query_by_label_contains("hello from task").is_none());

    // A long-running command can be cancelled from the panel.
    h.get_by_label("Edit…").click();
    frames(&mut h, 2);
    let mut draft = match &h.state().dialog {
        Some(Dialog::TaskEditor(d)) => (**d).clone(),
        _ => panic!("editor"),
    };
    draft.args = "sleep".into();
    h.state_mut().dialog = Some(Dialog::TaskEditor(Box::new(draft)));
    frames(&mut h, 1);
    h.get_by_label("Save").click();
    frames(&mut h, 2);
    h.get_by_label("Start").click();
    wait_until(&mut h, "running", |app| {
        run_state(app) == Some(ide_core::tasks::RunState::Running)
    });
    h.get_by_label("Cancel").click();
    wait_until(&mut h, "cancelled", |app| {
        run_state(app) == Some(ide_core::tasks::RunState::Cancelled)
    });
    h.get_by_label_contains("Say hello: cancelled");
}

#[cfg(unix)]
#[test]
fn the_terminal_runs_the_shell_in_the_folder() {
    let f = fixture();
    let mut h = launch(&f);
    // Restricted folders get no terminal.
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::Backtick);
    frames(&mut h, 2);
    assert!(h.state().ide.terminals().is_empty());
    assert!(
        h.state()
            .terminal
            .error
            .as_deref()
            .is_some_and(|e| e.contains("restricted")),
        "{:?}",
        h.state().terminal.error
    );

    h.state_mut().ide.set_workspace_trust(true).unwrap();
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::Backtick);
    frames(&mut h, 2);
    let (id, _) = h.state().ide.terminals()[0].clone();
    h.get_by_label_contains("Terminal: ").click();
    frames(&mut h, 2);
    assert!(h.state().terminal.focused);
    // One output line holds the marker and the folder, so the check does
    // not depend on how many rows the panel shows.
    h.event(egui::Event::Text("echo ui''-term:$(pwd -P)".into()));
    h.key_press(Key::Enter);
    let contents = |app: &AxiomApp| app.ide.terminal(id).unwrap().contents();
    wait_until(&mut h, "the shell output", |app| {
        contents(app).contains("ui-term:")
    });
    let expected = format!("ui-term:{}", f.root.display());
    assert!(
        contents(h.state()).replace('\n', "").contains(&expected),
        "{expected} in {:?}",
        contents(h.state())
    );
    // Ctrl+P goes to the shell, not to Quick Open, while it has focus.
    h.key_press_modifiers(Modifiers::COMMAND, Key::P);
    frames(&mut h, 2);
    assert!(h.state().dialog.is_none());
    // Ctrl+1 returns to the editor (none open: focus just leaves).
    h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::U);
    frames(&mut h, 2);
    assert!(
        h.state().tasks.open,
        "shortcuts with Shift still reach the app"
    );
    // Revoking trust closes it.
    h.state_mut().ide.set_workspace_trust(false).unwrap();
    frames(&mut h, 2);
    assert!(h.state().ide.terminals().is_empty());
}

// ---- AI (with a local OpenAI-compatible fake provider) -------------------------

/// Builds a reply's chunks from the request body.
type EchoFn = Box<dyn Fn(&str) -> Vec<String> + Send>;

/// What the fake provider answers to one request.
enum Reply {
    /// Stream these text chunks, waiting `pause` before the end.
    Stream(Vec<String>, Duration),
    /// Build the chunks from the request body.
    Echo(EchoFn),
    /// An HTTP error status.
    Status(u16),
    /// One tool call (name and arguments) built from the request body.
    Tool(ToolFn),
}

/// Builds a tool call from the request body.
type ToolFn = Box<dyn Fn(&str) -> (String, serde_json::Value) + Send>;

struct FakeAi {
    url: String,
    /// Request bodies, in arrival order.
    requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

fn read_http(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if data.len() >= end + 4 + length {
                return String::from_utf8_lossy(&data[end + 4..end + 4 + length]).into_owned();
            }
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return String::new(),
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    }
}

/// A loopback OpenAI-compatible server answering requests in order (each
/// connection on its own thread, so a slow answer does not block others).
fn fake_ai(replies: Vec<Reply>) -> FakeAi {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let replies = std::sync::Arc::new(std::sync::Mutex::new(
        replies
            .into_iter()
            .collect::<std::collections::VecDeque<_>>(),
    ));
    let seen = std::sync::Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let seen = std::sync::Arc::clone(&seen);
            let replies = std::sync::Arc::clone(&replies);
            std::thread::spawn(move || {
                let body = read_http(&mut stream);
                seen.lock().unwrap().push(body.clone());
                let reply = replies.lock().unwrap().pop_front();
                let (chunks, pause) = match reply {
                    Some(Reply::Stream(chunks, pause)) => (chunks, pause),
                    Some(Reply::Echo(f)) => (f(&body), Duration::ZERO),
                    Some(Reply::Status(code)) => {
                        let text = format!(
                            "HTTP/1.1 {code} Error\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                        );
                        let _ = stream.write_all(text.as_bytes());
                        return;
                    }
                    Some(Reply::Tool(f)) => {
                        let (name, args) = f(&body);
                        let call = serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                            "index": 0, "id": "call1", "type": "function",
                            "function": {"name": name, "arguments": args.to_string()}}]}}]});
                        let end = serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]});
                        let text = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {call}\n\ndata: {end}\n\ndata: [DONE]\n\n"
                        );
                        let _ = stream.write_all(text.as_bytes());
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                        return;
                    }
                    None => (vec!["(no scripted reply)".into()], Duration::ZERO),
                };
                let mut out = String::from(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                );
                for chunk in chunks {
                    let event =
                        serde_json::json!({"choices": [{"index": 0, "delta": {"content": chunk}}]});
                    out.push_str(&format!("data: {event}\n\n"));
                }
                if stream.write_all(out.as_bytes()).is_err() {
                    return;
                }
                let _ = stream.flush();
                std::thread::sleep(pause);
                let end = serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
                let _ = stream.write_all(format!("data: {end}\n\ndata: [DONE]\n\n").as_bytes());
                let _ = stream.shutdown(std::net::Shutdown::Write);
            });
        }
    });
    FakeAi { url, requests }
}

fn ai_settings(f: &Fixture, url: &str, extra: &str) {
    fs::create_dir_all(&f.config).unwrap();
    fs::write(
        f.config.join("settings.toml"),
        format!(
            "[ai]\n{extra}\n[[ai.providers]]\nid = \"local\"\nkind = \"local\"\nbase_url = \"{url}\"\nmodels = [\"m\"]\n\n[ai.routes]\nchat = \"local/m\"\ninline = \"local/m\"\nedit = \"local/m\"\n"
        ),
    )
    .unwrap();
}

fn command(h: &mut Harness<'static, AxiomApp>, id: &str) {
    let ctx = h.ctx.clone();
    h.state_mut().run_command(id, &ctx);
    h.step();
}

fn chat_status(app: &AxiomApp) -> String {
    app.chat.status.clone()
}

fn last_answer(app: &AxiomApp) -> String {
    app.chat
        .turns
        .iter()
        .rev()
        .find(|t| t.role == super::ai_ui::Role::Assistant)
        .map(|t| t.text.clone())
        .unwrap_or_default()
}

fn notes(app: &AxiomApp) -> String {
    app.chat
        .turns
        .iter()
        .filter(|t| t.role == super::ai_ui::Role::Note)
        .map(|t| t.text.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn without_a_provider_the_chat_explains_setup_and_editing_still_works() {
    use ide_core::commands::ids;
    let f = fixture();
    let mut h = launch(&f);
    wait_until(&mut h, "the folder to open", |app| {
        app.ide.workspace().is_some()
    });
    open_from_explorer(&mut h, &f, "src/main.rs");
    command(&mut h, ids::AI_CHAT);
    frames(&mut h, 2);
    h.get_by_label("AI is not set up");
    command(&mut h, ids::EXPLAIN_SELECTION);
    assert!(h.state().dialog.is_none(), "nothing to preview");
    let before = active_text(h.state());
    h.get_by_label("Editor: main.rs").click();
    h.step();
    h.get_by_label("Editor: main.rs").type_text("x");
    frames(&mut h, 2);
    let after = active_text(h.state());
    assert_eq!(after.len(), before.len() + 1, "the editor is unaffected");

    // Configured but switched off: the panel offers to turn it on.
    let ai = fake_ai(vec![]);
    let f2 = fixture();
    ai_settings(&f2, &ai.url, "enabled = false");
    let mut h = launch(&f2);
    wait_until(&mut h, "the folder to open", |app| {
        app.ide.workspace().is_some()
    });
    command(&mut h, ids::AI_CHAT);
    frames(&mut h, 2);
    h.get_by_label("AI is turned off");
    h.get_by_label("Turn AI On").click();
    frames(&mut h, 2);
    assert!(h.state().ide.ai_enabled());
    h.get_by_label("Preview and Send…");
    assert!(
        ai.requests.lock().unwrap().is_empty(),
        "nothing was contacted"
    );
}

#[test]
fn chat_previews_exactly_streams_cancels_retries_and_links_only_real_files() {
    use ide_core::commands::ids;
    let f = fixture();
    let ai = fake_ai(vec![
        // Held open until cancelled.
        Reply::Stream(vec!["Thinking".into()], Duration::from_secs(20)),
        Reply::Status(500),
        Reply::Status(500),
        Reply::Stream(
            vec![
                "It calls `old`. ".into(),
                "```rust\nfn old() {}\n```\n".into(),
                "See src/util.rs:1 (not ../secret.rs or https://example.invalid/x.rs).".into(),
            ],
            Duration::ZERO,
        ),
    ]);
    ai_settings(&f, &ai.url, "");
    let mut h = launch(&f);
    wait_until(&mut h, "the folder to open", |app| {
        app.ide.workspace().is_some()
    });
    open_from_explorer(&mut h, &f, "src/main.rs");
    let doc = h.state().active.unwrap();
    h.state_mut().ide.select_all(doc);
    command(&mut h, ids::AI_CHAT);
    frames(&mut h, 2);
    h.get_by_label("Selection").click();
    frames(&mut h, 2);
    h.get_by_label("Remove selection");
    h.get_by_label("Message to AI").click();
    h.step();
    h.get_by_label("Message to AI")
        .type_text("What does this call?");
    h.step();
    h.get_by_label("Preview and Send…").click();
    frames(&mut h, 2);
    // The preview is the exact request: destination, context and body.
    let preview = match &h.state().dialog {
        Some(Dialog::AiPreview { prepared, .. }) => prepared.preview(),
        _ => panic!("no preview"),
    };
    assert!(
        preview.contains(&format!("local at {}", ai.url)),
        "{preview}"
    );
    assert!(preview.contains("What does this call?"));
    assert!(preview.contains("old();"));
    assert!(
        ai.requests.lock().unwrap().is_empty(),
        "nothing sent before approval"
    );
    h.get_by_label("Send").click();
    wait_until(&mut h, "streamed text", |app| {
        last_answer(app) == "Thinking"
    });
    assert_eq!(chat_status(h.state()), "Receiving…");
    h.get_by_label("Cancel").click();
    wait_until(&mut h, "the cancel", |app| chat_status(app) == "Cancelled");
    let sent = ai.requests.lock().unwrap()[0].clone();
    assert!(sent.contains("old();") && sent.contains("What does this call?"));

    // A provider failure is reported (after one automatic retry); the
    // editor keeps working.
    h.get_by_label("Retry").click();
    frames(&mut h, 2);
    h.get_by_label("Send").click();
    wait_until(&mut h, "the failure", |app| {
        chat_status(app).starts_with("Failed")
    });
    h.get_by_label("Editor: main.rs").click();
    h.step();
    h.key_press(Key::End);
    h.get_by_label("Editor: main.rs").type_text(" ");
    frames(&mut h, 2);
    assert!(h.state().ide.document(doc).unwrap().is_dirty());

    // Retry prepares again with fresh context and previews again.
    h.get_by_label("Retry").click();
    frames(&mut h, 2);
    assert!(matches!(h.state().dialog, Some(Dialog::AiPreview { .. })));
    h.get_by_label("Send").click();
    wait_until(&mut h, "the answer", |app| chat_status(app) == "Done");
    assert!(last_answer(h.state()).contains("fn old() {}"));

    h.get_by_label("Copy code block 1");
    // Only the real workspace file is a link; it opens at the line.
    assert!(h.query_by_label("../secret.rs").is_none());
    assert!(h.query_by_label("https://example.invalid/x.rs").is_none());
    h.get_by_label("src/util.rs:1").click();
    wait_until(&mut h, "the linked file", |app| {
        active_path(app).as_deref() == Some(&f.root.join("src/util.rs"))
    });
    // The answer joins the bounded history; Clear empties it.
    assert_eq!(h.state().chat.history.len(), 1);
    h.get_by_label("Clear").click();
    frames(&mut h, 2);
    assert!(h.state().chat.turns.is_empty() && h.state().chat.history.is_empty());
}

/// An edit plan for `src/main.rs`, echoing the revision the request shared.
fn plan_reply(body: &str, path: &str, new_file: &str) -> Vec<String> {
    let revision = body
        .split("revision=\\\"")
        .nth(1)
        .and_then(|r| r.split('\\').next())
        .unwrap_or("0")
        .to_owned();
    let plan = serde_json::json!({
        "explanation": "Rename the call",
        "evidence": ["old is renamed"],
        "conflicts": [],
        "changes": [{"path": path, "revision": revision, "edits": [
            {"start_line": 2, "end_line": 2, "old_text": "    old();\n", "new_text": "    renamed();\n"}
        ]}],
        "new_files": [{"path": new_file, "text": "pub fn renamed() {}\n"}]
    })
    .to_string();
    // Streamed in pieces, as a model would.
    let mid = plan.len() / 2;
    let split = (0..=mid).rev().find(|i| plan.is_char_boundary(*i)).unwrap();
    vec![plan[..split].to_owned(), plan[split..].to_owned()]
}

fn edit_selection(h: &mut Harness<'static, AxiomApp>, instruction: &str) {
    use ide_core::commands::ids;
    command(h, ids::AI_EDIT_SELECTION);
    frames(h, 2);
    h.get_by_label("Change to make").type_text(instruction);
    h.step();
    h.get_by_label("Preview Request…").click();
    // The dialog changes size; let it settle before clicking.
    frames(h, 6);
    assert!(
        matches!(h.state().dialog, Some(Dialog::AiPreview { .. })),
        "the edit request is previewed"
    );
    h.get_by_label("Send").click();
    h.step();
    h.step();
}

#[test]
fn ai_edit_proposals_are_reviewed_partially_or_fully_and_undone_together() {
    use ide_core::commands::ids;
    let f = fixture();
    let ai = fake_ai(vec![
        Reply::Echo(Box::new(|body| {
            plan_reply(body, "src/main.rs", "src/renamed.rs")
        })),
        Reply::Echo(Box::new(|body| {
            plan_reply(body, "src/main.rs", "src/renamed.rs")
        })),
        // Unsafe path, unshared file, free text: all refused.
        Reply::Echo(Box::new(|body| {
            plan_reply(body, "../outside.rs", "src/x.rs")
        })),
        Reply::Echo(Box::new(|body| plan_reply(body, "src/util.rs", "src/x.rs"))),
        Reply::Stream(vec!["Sure! I renamed it.".into()], Duration::ZERO),
        Reply::Echo(Box::new(|body| {
            plan_reply(body, "src/main.rs", "src/renamed.rs")
        })),
    ]);
    ai_settings(&f, &ai.url, "");
    let mut h = launch(&f);
    wait_until(&mut h, "the folder to open", |app| {
        app.ide.workspace().is_some()
    });
    open_from_explorer(&mut h, &f, "src/main.rs");
    let doc = h.state().active.unwrap();
    let original = active_text(h.state());

    // Accept only the new file: the main.rs edit is left out.
    h.state_mut().ide.select_all(doc);
    edit_selection(&mut h, "rename old to renamed");
    wait_until(&mut h, "the review", |app| {
        matches!(app.dialog, Some(Dialog::Review(_)))
    });
    if let Some(Dialog::Review(review)) = &mut h.state_mut().dialog {
        assert_eq!(review.proposal.explanation, "Rename the call");
        assert!(matches!(
            review.proposal.source,
            ide_core::transaction::ProposalSource::Ai(_)
        ));
        review.accepted[0][0] = false;
    }
    h.get_by_label("Apply selected").click();
    frames(&mut h, 3);
    assert_eq!(h.state().ide.document(doc).unwrap().text.text(), original);
    let new_doc = h
        .state()
        .ide
        .documents()
        .find(|d| d.path.ends_with("src/renamed.rs"))
        .map(|d| d.id)
        .expect("the new file is open, unsaved");
    assert!(!f.root.join("src/renamed.rs").exists(), "nothing saved");
    command(&mut h, ids::UNDO_TRANSACTION);
    frames(&mut h, 2);
    assert!(h.state().ide.document(new_doc).is_none() || !f.root.join("src/renamed.rs").exists());

    // Accept everything, then undo both files as one change.
    h.state_mut().ide.select_all(doc);
    edit_selection(&mut h, "rename old to renamed");
    wait_until(&mut h, "the review", |app| {
        matches!(app.dialog, Some(Dialog::Review(_)))
    });
    h.get_by_label("Apply selected").click();
    frames(&mut h, 3);
    assert_eq!(
        h.state().ide.document(doc).unwrap().text.text(),
        "fn main() {\n    renamed();\n}\n"
    );
    assert!(
        h.state()
            .ide
            .documents()
            .any(|d| d.path.ends_with("src/renamed.rs"))
    );
    command(&mut h, ids::UNDO_TRANSACTION);
    frames(&mut h, 2);
    assert_eq!(h.state().ide.document(doc).unwrap().text.text(), original);
    assert!(
        !h.state()
            .ide
            .documents()
            .any(|d| d.path.ends_with("src/renamed.rs"))
    );

    // Malicious or malformed answers never reach a review.
    for (expect, _) in [
        ("unsafe path", 0),
        ("not shared", 1),
        ("not a single JSON", 2),
    ] {
        h.state_mut().ide.select_all(doc);
        edit_selection(&mut h, "rename");
        wait_until(&mut h, "the answer", |app| chat_status(app) == "Done");
        frames(&mut h, 2);
        assert!(
            !matches!(h.state().dialog, Some(Dialog::Review(_))),
            "{expect}: no review"
        );
        assert!(
            notes(h.state()).contains(expect),
            "{expect}: {}",
            notes(h.state())
        );
    }
    assert_eq!(h.state().ide.document(doc).unwrap().text.text(), original);

    // A stale answer: the document changed while the model was answering.
    h.state_mut().ide.select_all(doc);
    edit_selection(&mut h, "rename");
    h.state_mut().ide.edit(
        doc,
        ide_core::text::EditCommand::Insert("// edited\n".into()),
    );
    wait_until(&mut h, "the answer", |app| chat_status(app) == "Done");
    frames(&mut h, 2);
    assert!(!matches!(h.state().dialog, Some(Dialog::Review(_))));
    assert!(notes(h.state()).contains("changed since it was shared"));
    assert_eq!(ai.requests.lock().unwrap().len(), 6);
}

#[test]
fn ghost_text_needs_the_opt_in_yields_to_completion_and_is_invalidated() {
    use ide_core::commands::ids;
    let f = fixture();
    fs::write(
        f.root.join("src/main.rs"),
        "fn helper(a: i32) {}\nfn main() {\n    hel\n}\n",
    )
    .unwrap();
    let ai = fake_ai(vec![
        Reply::Stream(vec!["per(1);".into()], Duration::ZERO),
        Reply::Stream(vec!["```rust\n(1);\n```".into()], Duration::ZERO),
        // Still streaming when the user types.
        Reply::Stream(vec!["late".into()], Duration::from_secs(2)),
        Reply::Stream(vec!["auto".into()], Duration::ZERO),
    ]);
    ai_settings(&f, &ai.url, "[ai.inline]\nauto = true\ndebounce_ms = 100\n");
    let args = Args {
        path: Some(f.root.clone()),
        config: Some(f.config.clone()),
        language_servers: vec![(
            ide_core::languages::LanguageId::new("rust"),
            Some(ide_core::languages::lsp::ServerConfig {
                id: "fake-lsp".into(),
                command: fake_server(),
                args: vec!["--semantic".into()],
                settings: None,
            }),
        )],
        ..Args::default()
    };
    let mut h = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .build_eframe(move |cc| AxiomApp::new(cc, args, Instant::now()));
    wait_until(&mut h, "the folder to open", |app| {
        app.ide.workspace().is_some()
    });
    h.state_mut().ide.set_workspace_trust(true).unwrap();
    open_from_explorer(&mut h, &f, "src/main.rs");
    let doc = h.state().active.unwrap();
    wait_until(&mut h, "the language server", |app| {
        matches!(
            app.ide.language_status(app.active.unwrap()).semantic,
            ide_core::SemanticStatus::Service {
                state: ide_core::languages::lsp::ServiceState::Running,
                ..
            }
        )
    });
    h.get_by_label("Editor: main.rs").click();
    h.step();
    h.key_press_modifiers(Modifiers::COMMAND, Key::Home);
    h.key_press(Key::ArrowDown);
    h.key_press(Key::ArrowDown);
    h.key_press(Key::End);
    h.step();

    // Without the folder opt-in nothing is sent; the trigger offers it.
    command(&mut h, ids::AI_INLINE_SUGGEST);
    frames(&mut h, 2);
    assert!(matches!(
        h.state().dialog,
        Some(Dialog::AllowInline { remote: false, .. })
    ));
    assert!(ai.requests.lock().unwrap().is_empty());
    h.get_by_label("Allow").click();
    frames(&mut h, 2);
    assert!(h.state().dialog.is_none());

    let ghost = |app: &AxiomApp| app.inline.ghost.as_ref().and_then(|g| g.text.clone());
    command(&mut h, ids::AI_INLINE_SUGGEST);
    wait_until(&mut h, "a suggestion", |app| ghost(app).is_some());
    assert_eq!(ghost(h.state()).as_deref(), Some("per(1);"));
    let sent = ai.requests.lock().unwrap()[0].clone();
    assert!(sent.contains("hel<|cursor|>"), "{sent}");

    // The semantic popup owns Tab first: it accepts the completion, and
    // the suggestion (for the old text) is dropped.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Space);
    wait_until(&mut h, "suggestions", |app| {
        app.ide
            .completion()
            .is_some_and(|c| !c.loading && !c.entries.is_empty())
    });
    assert!(ghost(h.state()).is_some(), "both are shown");
    h.key_press(Key::Tab);
    wait_until(&mut h, "the completion", |app| {
        app.ide.completion().is_none()
    });
    frames(&mut h, 2);
    assert!(
        active_text(h.state()).contains("    helper\n"),
        "{}",
        active_text(h.state())
    );
    assert!(
        ghost(h.state()).is_none(),
        "the edit invalidated the suggestion"
    );

    // Tab accepts a suggestion as one undoable change; nothing is saved.
    let before = active_text(h.state());
    command(&mut h, ids::AI_INLINE_SUGGEST);
    wait_until(&mut h, "a suggestion", |app| ghost(app).is_some());
    assert_eq!(ghost(h.state()).as_deref(), Some("(1);"));
    h.key_press(Key::Tab);
    frames(&mut h, 2);
    assert!(active_text(h.state()).contains("    helper(1);\n"));
    assert!(h.state().ide.document(doc).unwrap().is_dirty());
    assert_eq!(
        fs::read_to_string(f.root.join("src/main.rs")).unwrap(),
        "fn helper(a: i32) {}\nfn main() {\n    hel\n}\n"
    );
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    frames(&mut h, 2);
    assert_eq!(active_text(h.state()), before);

    // Moving the caret while a request runs cancels it; its late answer
    // is never shown.
    command(&mut h, ids::AI_INLINE_SUGGEST);
    wait_until(&mut h, "the request", |app| {
        app.inline.ghost.as_ref().is_some_and(|g| g.job.is_some())
    });
    h.key_press(Key::ArrowLeft);
    frames(&mut h, 2);
    assert!(h.state().inline.ghost.is_none());
    let deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < deadline {
        h.step();
        assert!(ghost(h.state()).is_none(), "a stale answer was shown");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(h.state().ide.document(doc).unwrap().text.text(), before);

    // Escape dismisses; automatic requests follow a typing pause.
    let asked = ai.requests.lock().unwrap().len();
    h.key_press(Key::End);
    h.get_by_label("Editor: main.rs").type_text(";");
    wait_until(&mut h, "an automatic suggestion", |app| {
        ghost(app).is_some()
    });
    assert_eq!(
        ai.requests.lock().unwrap().len(),
        asked + 1,
        "one request per pause"
    );
    h.key_press(Key::Escape);
    frames(&mut h, 2);
    assert!(h.state().inline.ghost.is_none());
    assert!(!active_text(h.state()).contains("auto"));

    // Stopping withdraws the opt-in.
    command(&mut h, ids::AI_STOP_INLINE);
    h.get_by_label("Editor: main.rs").type_text(" ");
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        h.step();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(ai.requests.lock().unwrap().len(), asked + 1);
}

fn agent_settings(f: &Fixture, url: &str) {
    fs::create_dir_all(&f.config).unwrap();
    fs::write(
        f.config.join("settings.toml"),
        format!(
            "[ai]\n[[ai.providers]]\nid = \"local\"\nkind = \"local\"\nbase_url = \"{url}\"\nmodels = [\"m\"]\n\n[ai.providers.model_options.\"m\"]\ntools = true\n\n[ai.routes]\nchat = \"local/m\"\nagent = \"local/m\"\n"
        ),
    )
    .unwrap();
}

fn agent_state(app: &AxiomApp) -> String {
    app.agent
        .run
        .as_ref()
        .map_or_else(String::new, |r| r.state().label())
}

#[test]
fn the_agent_plans_reads_proposes_for_review_and_stops_on_request() {
    use ide_core::commands::ids;
    let f = fixture();
    let ai = fake_ai(vec![
        Reply::Stream(
            vec!["1. Read util.rs\n2. Rename old".into()],
            Duration::ZERO,
        ),
        Reply::Tool(Box::new(|_| {
            (
                "axiom__read_range__v1".into(),
                serde_json::json!({"path": "src/util.rs", "start_line": 1, "end_line": 1}),
            )
        })),
        Reply::Tool(Box::new(|body| {
            // The revision the read tool reported, echoed back.
            let revision = body
                .split("(revision ")
                .nth(1)
                .and_then(|r| r.split(',').next())
                .unwrap()
                .to_owned();
            (
                "axiom__propose_edit__v1".into(),
                serde_json::json!({"explanation": "rename", "changes": [{"path": "src/util.rs",
                    "revision": revision, "edits": [{"start_line": 1, "end_line": 1,
                    "old_text": "pub fn old() {}\n", "new_text": "pub fn renamed() {}\n"}]}]}),
            )
        })),
        Reply::Stream(vec!["Renamed old to renamed.".into()], Duration::ZERO),
        Reply::Stream(vec!["1. Wait".into()], Duration::ZERO),
        Reply::Stream(vec!["thinking".into()], Duration::from_secs(20)),
    ]);
    agent_settings(&f, &ai.url);
    let mut h = launch(&f);
    wait_until(&mut h, "the folder to open", |app| {
        app.ide.workspace().is_some()
    });
    command(&mut h, ids::AI_AGENT);
    frames(&mut h, 2);
    h.state_mut().agent.objective = "Rename old to renamed".into();
    h.get_by_label("I accept that the cost of this run cannot be calculated (no prices configured, or usage not reported)").click();
    frames(&mut h, 2);
    h.get_by_label("Start").click();
    wait_until(&mut h, "the plan", |app| {
        agent_state(app) == "waiting for plan approval"
    });
    let first = ai.requests.lock().unwrap()[0].clone();
    assert!(
        !first.contains("pub fn old"),
        "no workspace content before approval"
    );
    assert!(
        !first.contains("\"tools\""),
        "no tools offered for the plan"
    );

    h.get_by_label("Approve plan").click();
    wait_until(&mut h, "the proposal", |app| {
        agent_state(app) == "waiting for proposal review"
    });
    assert!(ai.requests.lock().unwrap()[1].contains("axiom__run_task__v1"));
    h.get_by_label("Review proposal").click();
    wait_until(&mut h, "the review", |app| {
        matches!(app.dialog, Some(Dialog::Review(_)))
    });
    h.get_by_label("Apply selected").click();
    wait_until(&mut h, "the end", |app| agent_state(app) == "finished");
    let util = h
        .state()
        .ide
        .documents()
        .find(|d| d.path.ends_with("src/util.rs"))
        .unwrap();
    assert_eq!(util.text.text(), "pub fn renamed() {}\n");
    assert_eq!(
        fs::read_to_string(f.root.join("src/util.rs")).unwrap(),
        "pub fn old() {}\n",
        "not saved"
    );
    let last = ai.requests.lock().unwrap().last().unwrap().clone();
    assert!(last.contains("The user applied the proposal"), "{last}");
    let audit: Vec<String> = h
        .state()
        .agent
        .run
        .as_ref()
        .unwrap()
        .audit()
        .iter()
        .map(|a| a.tool.clone())
        .collect();
    assert_eq!(audit, vec!["axiom.read_range@1", "axiom.propose_edit@1"]);

    // A second run, stopped while the model is answering.
    h.get_by_label("New run").click();
    frames(&mut h, 3);
    h.state_mut().agent.objective = "Something".into();
    h.get_by_label("Start").click();
    wait_until(&mut h, "the plan", |app| {
        agent_state(app) == "waiting for plan approval"
    });
    h.get_by_label("Approve plan").click();
    wait_until(&mut h, "the request", |_| {
        ai.requests.lock().unwrap().len() == 6
    });
    h.get_by_label("Stop").click();
    frames(&mut h, 3);
    assert_eq!(agent_state(h.state()), "stopped: stopped by you");
    wait_until(&mut h, "the request to end", |app| {
        app.ai_service
            .as_ref()
            .is_some_and(|s| s.active_jobs() == 0)
    });
}

#[test]
fn debugger_state_is_shared_only_after_its_own_permission() {
    use ide_core::commands::ids;
    let f = fixture();
    let ai = fake_ai(Vec::new());
    agent_settings(&f, &ai.url);
    let mut h = launch(&f);
    wait_until(&mut h, "the folder to open", |app| {
        app.ide.workspace().is_some()
    });
    command(&mut h, ids::AI_EXPLAIN_DEBUGGER);
    assert!(notes_text(h.state()).contains("not paused"));
    assert!(h.state().dialog.is_none());

    command(&mut h, ids::AI_ALLOW_DEBUGGER);
    frames(&mut h, 2);
    assert!(matches!(
        h.state().dialog,
        Some(Dialog::AllowDebugger { .. })
    ));
    h.get_by_label("Cancel").click();
    frames(&mut h, 2);
    assert!(!h.state().debugger_shared());
    command(&mut h, ids::AI_ALLOW_DEBUGGER);
    frames(&mut h, 2);
    h.get_by_label("Allow").click();
    frames(&mut h, 2);
    assert!(h.state().debugger_shared());
    command(&mut h, ids::AI_STOP_DEBUGGER);
    assert!(!h.state().debugger_shared());
    assert!(ai.requests.lock().unwrap().is_empty(), "nothing was sent");
}

fn notes_text(app: &AxiomApp) -> String {
    format!("{:?}", app.notices)
}

#[path = "acceptance_tests.rs"]
mod acceptance;
