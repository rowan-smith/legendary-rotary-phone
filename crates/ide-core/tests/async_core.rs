//! Revision safety of asynchronous work: stale results are dropped, the
//! calling (UI) thread never waits on background work, and positions from
//! language servers are converted strictly.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use ide_core::config::ConfigPaths;
use ide_core::documents::{DiagnosticsFreshness, DocumentId};
use ide_core::languages::LanguageId;
use ide_core::languages::lsp::{ServerConfig, ServiceState};
use ide_core::text::{EditCommand, Movement, Selection, TextPosition};
use ide_core::{BackgroundLimits, Ide, IdeEvent, IdeOptions, OpenRequest, SemanticStatus};

fn fake_server() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    let path = dir.join(format!("ide-fake-lsp{}", std::env::consts::EXE_SUFFIX));
    if !path.exists() {
        let status = Command::new(env!("CARGO"))
            .args(["build", "-p", "ide-languages", "--bin", "ide-fake-lsp"])
            .status()
            .unwrap();
        assert!(status.success());
    }
    path
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    config: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    // The workspace stores canonical paths; on macOS the temporary folder
    // is reached through the `/var` → `/private/var` link.
    let root = ide_core::workspace::canonicalize(dir.path())
        .unwrap()
        .join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {\n    helper();\n}\n").unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn helper() {}\n").unwrap();
    Fixture {
        config: dir.path().join("config"),
        root,
        _dir: dir,
    }
}

fn ide_with(f: &Fixture, args: &[&str], background: BackgroundLimits) -> Ide {
    let mut options = IdeOptions::new(ConfigPaths::at(&f.config));
    options.server_overrides = vec![(
        LanguageId::new("rust"),
        Some(ServerConfig {
            id: "rust-analyzer".into(),
            command: fake_server(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            settings: None,
        }),
    )];
    options.background = background;
    Ide::new(options)
}

fn poll_until(ide: &mut Ide, mut done: impl FnMut(&mut Ide, &[IdeEvent]) -> bool) -> Vec<IdeEvent> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut all = Vec::new();
    while Instant::now() < deadline {
        let events = ide.poll(Instant::now());
        all.extend(events.iter().cloned());
        if done(ide, &events) {
            return all;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out; events so far: {all:?}");
}

/// Poll for `duration`, returning every event.
fn poll_for(ide: &mut Ide, duration: Duration) -> Vec<IdeEvent> {
    let end = Instant::now() + duration;
    let mut all = Vec::new();
    while Instant::now() < end {
        all.extend(ide.poll(Instant::now()));
        std::thread::sleep(Duration::from_millis(5));
    }
    all
}

fn running(ide: &mut Ide, id: DocumentId) {
    poll_until(ide, |ide, _| {
        matches!(
            ide.language_status(id).semantic,
            SemanticStatus::Service {
                state: ServiceState::Running,
                ..
            }
        )
    });
}

fn caret_at(ide: &mut Ide, id: DocumentId, line: usize, column: usize) {
    let offset = ide
        .document(id)
        .unwrap()
        .text
        .position_to_char(TextPosition::new(line, column));
    ide.set_selection(id, Selection::caret(offset));
}

fn trusted(f: &Fixture, args: &[&str]) -> (Ide, DocumentId) {
    let mut ide = ide_with(f, args, BackgroundLimits::default());
    ide.open_workspace(&f.root).unwrap();
    ide.set_workspace_trust(true).unwrap();
    let main = ide.open_file(&f.root.join("src/main.rs")).unwrap();
    running(&mut ide, main);
    (ide, main)
}

fn navigations(events: &[IdeEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, IdeEvent::Navigate(_)))
        .count()
}

#[test]
fn a_definition_answered_after_an_edit_restart_or_close_is_dropped() {
    let f = fixture();
    let (mut ide, main) = trusted(&f, &["--definition-delay-ms", "300"]);
    // The fake server resolves definitions among open documents.
    ide.open_file(&f.root.join("src/lib.rs")).unwrap();

    // Control: untouched, the delayed answer navigates.
    caret_at(&mut ide, main, 1, 6);
    ide.goto_definition(main).unwrap();
    let events = poll_until(&mut ide, |_, e| navigations(e) > 0);
    assert_eq!(navigations(&events), 1);

    // Edit before the answer: dropped (and cancelled on the server).
    caret_at(&mut ide, main, 1, 6);
    ide.goto_definition(main).unwrap();
    assert!(
        ide.pending_request(ide_core::tickets::RequestKind::Definition)
            .is_some()
    );
    ide.move_caret(main, Movement::DocumentEnd, false);
    ide.edit(main, EditCommand::Type("//".into()));
    assert!(
        ide.pending_request(ide_core::tickets::RequestKind::Definition)
            .is_none(),
        "edit invalidates the ticket"
    );
    assert_eq!(
        navigations(&poll_for(&mut ide, Duration::from_millis(600))),
        0
    );

    // Caret moved: dropped.
    caret_at(&mut ide, main, 1, 6);
    ide.goto_definition(main).unwrap();
    caret_at(&mut ide, main, 0, 0);
    assert_eq!(
        navigations(&poll_for(&mut ide, Duration::from_millis(600))),
        0
    );

    // Service restarted: dropped.
    caret_at(&mut ide, main, 1, 6);
    ide.goto_definition(main).unwrap();
    ide.restart_language_services();
    assert_eq!(
        navigations(&poll_for(&mut ide, Duration::from_millis(600))),
        0
    );
    running(&mut ide, main);

    // Closed, then reopened at the same path: the new document gets a new
    // id and the old answer is not applied to it.
    caret_at(&mut ide, main, 1, 6);
    ide.goto_definition(main).unwrap();
    ide.close_document(main, true).unwrap();
    let reopened = ide.open_file(&f.root.join("src/main.rs")).unwrap();
    assert_ne!(reopened, main);
    assert_eq!(
        navigations(&poll_for(&mut ide, Duration::from_millis(600))),
        0
    );
}

#[test]
fn saving_while_typing_keeps_new_edits_dirty_and_records_what_was_written() {
    let f = fixture();
    let mut ide = ide_with(&f, &[], BackgroundLimits::default());
    ide.open_workspace(&f.root).unwrap();
    let path = f.root.join("src/lib.rs");
    let id = ide.open_file(&path).unwrap();
    ide.move_caret(id, Movement::DocumentEnd, false);
    ide.edit(id, EditCommand::Type("// a".into()));
    ide.save_async(id).unwrap();
    assert!(ide.is_saving(id));
    // Typing continues while the write is in flight (merges into the same
    // undo group unless the save sealed it).
    ide.edit(id, EditCommand::Type("b".into()));
    let events = ide.wait_for_background(Duration::from_secs(10));
    assert!(events.contains(&IdeEvent::Saved(id)), "{events:?}");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "pub fn helper() {}\n// a"
    );
    assert!(ide.document(id).unwrap().is_dirty(), "`b` is not on disk");
    // The recorded fingerprint is the written content: no false conflict.
    assert!(ide.check_external_changes().is_empty());
    ide.save(id).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "pub fn helper() {}\n// ab"
    );
}

#[test]
fn a_reload_or_open_that_finishes_after_newer_state_is_dropped() {
    let f = fixture();
    let mut ide = ide_with(&f, &[], BackgroundLimits::default());
    ide.open_workspace(&f.root).unwrap();
    let path = f.root.join("src/lib.rs");
    let id = ide.open_file(&path).unwrap();
    fs::write(&path, "pub fn changed() {}\n").unwrap();

    // Hold the worker so the reload result arrives after the edit.
    ide.occupy_background_for_test(Duration::from_millis(200));
    ide.reload_async(id).unwrap();
    ide.edit(id, EditCommand::Type("typed ".into()));
    let events = ide.wait_for_background(Duration::from_secs(10));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, IdeEvent::Notice(n) if n.text().contains("cancelled"))),
        "{events:?}"
    );
    assert_eq!(
        ide.document(id).unwrap().text.text(),
        "typed pub fn helper() {}\n",
        "the edit survives"
    );

    // An open requested for the previous workspace is not applied to the
    // new one.
    let other = tempfile::tempdir().unwrap();
    ide.close_document(id, true).unwrap();
    ide.occupy_background_for_test(Duration::from_millis(200));
    assert_eq!(
        ide.open_file_async(&f.root.join("src/main.rs")).unwrap(),
        OpenRequest::Started
    );
    ide.open_workspace(other.path()).unwrap();
    let events = ide.wait_for_background(Duration::from_secs(10));
    assert_eq!(navigations(&events), 0, "{events:?}");
    assert_eq!(ide.documents().count(), 0);
}

#[test]
fn the_calling_thread_never_waits_for_slow_file_work() {
    let f = fixture();
    let limits = BackgroundLimits {
        workers: 1,
        ..BackgroundLimits::default()
    };
    let mut ide = ide_with(&f, &[], limits);
    ide.open_workspace(&f.root).unwrap();
    let lib = ide.open_file(&f.root.join("src/lib.rs")).unwrap();
    ide.edit(lib, EditCommand::Type("x".into()));

    // A stuck disk: the only worker is busy for 1.5 s.
    ide.occupy_background_for_test(Duration::from_millis(1500));
    let started = Instant::now();
    assert_eq!(
        ide.open_file_async(&f.root.join("src/main.rs")).unwrap(),
        OpenRequest::Started
    );
    ide.save_async(lib).unwrap();
    ide.check_external_changes_async();
    let src = ide
        .workspace()
        .unwrap()
        .tree
        .find(&f.root.join("src"))
        .unwrap();
    ide.expand_directory(src).unwrap();
    for _ in 0..10 {
        ide.edit(lib, EditCommand::Type("y".into()));
        let _ = ide.poll(Instant::now());
    }
    // Functional check, not a benchmark: far below the worker's delay.
    assert!(
        started.elapsed() < Duration::from_millis(750),
        "{:?}",
        started.elapsed()
    );
    assert!(ide.workspace().unwrap().tree.node(src).loading);

    let events = ide.wait_for_background(Duration::from_secs(10));
    assert_eq!(navigations(&events), 1);
    assert!(events.contains(&IdeEvent::Saved(lib)));
    let tree = &ide.workspace().unwrap().tree;
    assert!(!tree.node(src).loading);
    assert_eq!(tree.node(src).children.as_ref().map(Vec::len), Some(2));
}

#[test]
fn background_work_is_bounded() {
    let f = fixture();
    let limits = BackgroundLimits {
        workers: 1,
        max_in_flight: 3,
        ..BackgroundLimits::default()
    };
    let mut ide = ide_with(&f, &[], limits);
    ide.open_workspace(&f.root).unwrap();
    ide.occupy_background_for_test(Duration::from_millis(300));
    let mut refused = 0;
    for name in ["a", "b", "c", "d", "e"] {
        if ide.open_file_async(&f.root.join(name)).is_err() {
            refused += 1;
        }
    }
    assert!(ide.background_jobs() <= 3);
    assert_eq!(refused, 3, "only the jobs within the limit were accepted");
    ide.wait_for_background(Duration::from_secs(10));
    assert_eq!(ide.background_jobs(), 0);
}

/// Reads reserve their limit until the result is taken, so documents
/// waiting in the result queue are bounded by bytes, not only by count;
/// everything is released once results are applied.
#[test]
fn background_reads_and_writes_are_bounded_by_bytes() {
    let f = fixture();
    let limits = BackgroundLimits {
        workers: 1,
        // Room for one read at the document limit (64 MiB), not two.
        max_read_bytes: 100 * 1024 * 1024,
        ..BackgroundLimits::default()
    };
    let mut ide = ide_with(&f, &[], limits);
    ide.open_workspace(&f.root).unwrap();
    ide.occupy_background_for_test(Duration::from_millis(300));
    assert!(ide.open_file_async(&f.root.join("src/lib.rs")).is_ok());
    let refused = ide
        .open_file_async(&f.root.join("src/main.rs"))
        .unwrap_err();
    assert_eq!(refused, ide_core::Busy::ReadBytes);
    assert!(ide.background_bytes().1 >= 64 * 1024 * 1024);
    let events = ide.wait_for_background(Duration::from_secs(10));
    assert_eq!(navigations(&events), 1);
    assert_eq!(ide.background_bytes(), (0, 0), "released when applied");
    // Now there is room again.
    assert!(ide.open_file_async(&f.root.join("src/main.rs")).is_ok());
    ide.wait_for_background(Duration::from_secs(10));
    assert_eq!(ide.background_bytes(), (0, 0));
}

#[test]
fn diagnostics_use_strict_utf16_positions_and_unversioned_ones_are_cleared_on_edit() {
    let f = fixture();
    fs::write(
        f.root.join("src/main.rs"),
        "fn main() {\n    let s = \"😀é\"; ERROR\n}\n",
    )
    .unwrap();
    let (mut ide, main) = trusted(&f, &[]);
    poll_until(&mut ide, |ide, _| {
        !ide.document(main).unwrap().diagnostics.is_empty()
    });
    let doc = ide.document(main).unwrap();
    assert_eq!(doc.diagnostics.len(), 1);
    assert_eq!(
        doc.text.slice_to_string(doc.diagnostics[0].range.clone()),
        "ERROR",
        "UTF-16 columns after an astral character"
    );
    assert!(matches!(
        doc.diagnostics_freshness,
        DiagnosticsFreshness::Versioned { mapped: false, .. }
    ));

    // A diagnostic on a line that does not exist is dropped, not clamped.
    ide.move_caret(main, Movement::DocumentEnd, false);
    ide.edit(main, EditCommand::Type("// BAD_RANGE".into()));
    poll_until(&mut ide, |ide, _| {
        matches!(
            ide.document(main).unwrap().diagnostics_freshness,
            DiagnosticsFreshness::Versioned { mapped: false, .. }
        )
    });
    let doc = ide.document(main).unwrap();
    assert_eq!(doc.diagnostics.len(), 1, "{:?}", doc.diagnostics);

    // Unversioned publications are never shifted onto newer text.
    let g = fixture();
    fs::write(g.root.join("src/main.rs"), "fn main() { ERROR }\n").unwrap();
    let (mut ide, main) = trusted(&g, &["--unversioned"]);
    poll_until(&mut ide, |ide, _| {
        !ide.document(main).unwrap().diagnostics.is_empty()
    });
    assert_eq!(
        ide.document(main).unwrap().diagnostics_freshness,
        DiagnosticsFreshness::Unversioned
    );
    ide.edit(main, EditCommand::Type("x".into()));
    let doc = ide.document(main).unwrap();
    assert!(doc.diagnostics.is_empty());
    assert_eq!(doc.diagnostics_freshness, DiagnosticsFreshness::None);
}

#[test]
fn exhausted_lsp_versions_reopen_the_document_at_version_zero() {
    let f = fixture();
    let record = f.root.parent().unwrap().join("record.jsonl");
    let record_arg = record.display().to_string();
    let (mut ide, main) = trusted(&f, &["--record", &record_arg]);
    ide.exhaust_lsp_versions_for_test(main);
    ide.move_caret(main, Movement::DocumentEnd, false);
    ide.edit(main, EditCommand::Type("// ERROR".into()));
    // The reopened document gets diagnostics for the new version 0.
    poll_until(&mut ide, |ide, _| {
        !ide.document(main).unwrap().diagnostics.is_empty()
    });
    let log = fs::read_to_string(&record).unwrap();
    let close = log
        .find("textDocument/didClose")
        .expect("closed on the server");
    let reopen = log[close..]
        .find("textDocument/didOpen")
        .map(|i| &log[close + i..])
        .expect("reopened");
    assert!(reopen.contains("\"version\":0"), "{reopen}");
    assert!(reopen.contains("// ERROR"));
}

#[test]
fn rapid_document_and_workspace_switching_applies_nothing_stale() {
    let f = fixture();
    let g = fixture();
    let mut ide = ide_with(&f, &[], BackgroundLimits::default());
    for round in 0..20 {
        let (this, other) = if round % 2 == 0 { (&f, &g) } else { (&g, &f) };
        ide.open_workspace(&this.root).unwrap();
        let _ = ide.open_file_async(&this.root.join("src/main.rs"));
        let _ = ide.open_file_async(&this.root.join("src/lib.rs"));
        let root = ide.workspace().unwrap().tree.root();
        let src = ide.workspace().unwrap().tree.find(&this.root.join("src"));
        if let Some(src) = src {
            let _ = ide.expand_directory(src);
        }
        let _ = root;
        if round % 3 == 0 {
            // Switch before anything finished.
            ide.open_workspace(&other.root).unwrap();
        }
        for doc in ide.documents() {
            assert!(
                doc.path.starts_with(ide.workspace().unwrap().root()),
                "{} leaked into {}",
                doc.path.display(),
                ide.workspace().unwrap().root().display()
            );
        }
        let _ = ide.poll(Instant::now());
    }
    let _ = ide.wait_for_background(Duration::from_secs(10));
    let root = ide.workspace().unwrap().root().to_path_buf();
    assert!(ide.documents().all(|d| d.path.starts_with(&root)));
    assert!(ide.documents().count() <= 2);
    assert_no_foreign_listing(&ide, &root);
}

fn assert_no_foreign_listing(ide: &Ide, root: &Path) {
    let tree = &ide.workspace().unwrap().tree;
    let mut pending = vec![tree.root()];
    while let Some(node) = pending.pop() {
        let node = tree.node(node);
        assert!(node.path.starts_with(root), "{}", node.path.display());
        pending.extend(node.children.iter().flatten().copied());
    }
}
