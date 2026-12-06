//! File operations and recovery of unsaved changes, on real files.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ide_core::config::ConfigPaths;
use ide_core::fileops::FileOpError;
use ide_core::recovery::RecoveryLimits;
use ide_core::text::{EditCommand, Selection};
use ide_core::{Ide, IdeEvent, IdeOptions};

struct Fixture {
    _dir: tempfile::TempDir,
    base: PathBuf,
    root: PathBuf,
    config: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = ide_core::workspace::canonicalize(dir.path()).unwrap();
    let root = base.join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "fn a() {}\n").unwrap();
    fs::write(root.join("notes.txt"), "notes\n").unwrap();
    Fixture {
        config: base.join("config"),
        root,
        base,
        _dir: dir,
    }
}

fn limits() -> RecoveryLimits {
    RecoveryLimits {
        debounce: Duration::ZERO,
        ..RecoveryLimits::default()
    }
}

fn ide_with(f: &Fixture, recovery: RecoveryLimits) -> Ide {
    let mut options = IdeOptions::new(ConfigPaths::at(&f.config));
    options.recovery = recovery;
    let mut ide = Ide::new(options);
    ide.open_workspace(&f.root).unwrap();
    ide
}

fn ide(f: &Fixture) -> Ide {
    ide_with(f, limits())
}

/// Poll until background work is done (two rounds: results can start more).
fn settle(ide: &mut Ide) -> Vec<IdeEvent> {
    let mut events = Vec::new();
    for _ in 0..3 {
        events.extend(ide.poll(Instant::now()));
        events.extend(ide.wait_for_background(Duration::from_secs(10)));
    }
    events
}

fn doc_at(ide: &Ide, path: &Path) -> Option<ide_core::documents::DocumentId> {
    ide.documents().find(|d| d.path == path).map(|d| d.id)
}

#[test]
fn creating_files_and_folders_never_replaces_and_stays_inside() {
    let f = fixture();
    let mut ide = ide(&f);
    let path = ide.create_file(&f.root.join("src"), "b.rs").unwrap();
    let events = settle(&mut ide);
    assert!(path.is_file());
    assert!(
        doc_at(&ide, &path).is_some(),
        "a new file opens: {events:?}"
    );
    assert!(matches!(
        ide.create_file(&f.root.join("src"), "b.rs"),
        Err(FileOpError::Exists(_))
    ));
    for bad in ["../x.rs", "a/b.rs", "", ".."] {
        assert!(
            matches!(
                ide.create_file(&f.root, bad),
                Err(FileOpError::InvalidName(_))
            ),
            "{bad}"
        );
    }
    assert!(matches!(
        ide.create_file(&f.base, "x.rs"),
        Err(FileOpError::Outside(_))
    ));
    let folder = ide.create_folder(&f.root, "lib").unwrap();
    settle(&mut ide);
    assert!(folder.is_dir());
}

#[test]
fn renaming_keeps_open_documents_and_their_unsaved_changes() {
    let f = fixture();
    let mut ide = ide(&f);
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    ide.set_selection(a, Selection::caret(0));
    ide.edit(a, EditCommand::Type("// mine\n".into()));

    let renamed = ide
        .rename_path(&f.root.join("src/a.rs"), "main.rs")
        .unwrap();
    settle(&mut ide);
    assert_eq!(ide.document(a).unwrap().path, renamed);
    assert!(ide.document(a).unwrap().is_dirty());
    assert_eq!(fs::read_to_string(&renamed).unwrap(), "fn a() {}\n");
    // Saving writes to the new name.
    ide.save(a).unwrap();
    assert!(fs::read_to_string(&renamed).unwrap().starts_with("// mine"));

    // A folder rename moves documents inside it.
    let moved = ide.rename_path(&f.root.join("src"), "source").unwrap();
    settle(&mut ide);
    assert_eq!(ide.document(a).unwrap().path, moved.join("main.rs"));

    // Never onto an existing entry, never the folder itself, never outside.
    assert!(matches!(
        ide.rename_path(&f.root.join("notes.txt"), "source"),
        Err(FileOpError::Exists(_))
    ));
    assert!(matches!(
        ide.rename_path(&f.root, "x"),
        Err(FileOpError::Root)
    ));
    assert!(matches!(
        ide.rename_path(&f.root.join("notes.txt"), "../escape.txt"),
        Err(FileOpError::InvalidName(_))
    ));
    assert!(f.root.join("notes.txt").exists());
}

#[test]
fn deleting_asks_about_unsaved_changes_and_closes_documents() {
    let f = fixture();
    let mut ide = ide(&f);
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    ide.edit(a, EditCommand::Type("x".into()));
    assert!(matches!(
        ide.delete_path(&f.root.join("src"), false),
        Err(FileOpError::Unsaved(_))
    ));
    assert!(f.root.join("src/a.rs").exists());
    ide.delete_path(&f.root.join("src"), true).unwrap();
    settle(&mut ide);
    assert!(!f.root.join("src").exists());
    assert!(ide.document(a).is_none());
    assert!(matches!(
        ide.delete_path(&f.root, true),
        Err(FileOpError::Root)
    ));
    assert!(matches!(
        ide.delete_path(&f.base.join("config"), true),
        Err(FileOpError::Outside(_) | FileOpError::Io(_))
    ));
}

#[cfg(unix)]
#[test]
fn deleting_a_link_never_touches_its_target() {
    let f = fixture();
    let mut ide = ide(&f);
    let outside = f.base.join("keep");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("data"), "keep").unwrap();
    std::os::unix::fs::symlink(&outside, f.root.join("link")).unwrap();
    ide.delete_path(&f.root.join("link"), false).unwrap();
    settle(&mut ide);
    assert!(fs::symlink_metadata(f.root.join("link")).is_err());
    assert_eq!(fs::read_to_string(outside.join("data")).unwrap(), "keep");
}

/// Snapshot files (instance lock files excluded).
fn recovery_files(f: &Fixture) -> Vec<PathBuf> {
    fs::read_dir(f.config.join("recovery"))
        .map(|r| {
            r.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_none_or(|e| e != "lock"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn unsaved_changes_survive_a_crash_and_recover_without_touching_disk() {
    let f = fixture();
    let path = f.root.join("src/a.rs");
    {
        let mut ide = ide(&f);
        let a = ide.open_file(&path).unwrap();
        ide.set_selection(a, Selection::caret(0));
        ide.edit(a, EditCommand::Type("// unsaved\n".into()));
        settle(&mut ide);
        assert_eq!(recovery_files(&f).len(), 1, "one record: metadata and text");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&f.config.join("recovery")), 0o700);
            for file in recovery_files(&f) {
                assert_eq!(mode(&file), 0o600, "{}", file.display());
            }
        }
        // The process "crashes": nothing is cleaned up.
        ide.abandon_for_tests();
    }
    let mut ide = ide(&f);
    let available = ide.recoverable().to_vec();
    assert_eq!(available.len(), 1);
    assert_eq!(available[0].path, path);
    let id = ide.recover(&available[0].key).unwrap();
    let doc = ide.document(id).unwrap();
    assert_eq!(doc.path, path);
    assert!(doc.is_dirty());
    assert_eq!(doc.text.text(), "// unsaved\nfn a() {}\n");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "fn a() {}\n",
        "disk untouched"
    );
    // Saving makes the snapshot unnecessary.
    ide.save(id).unwrap();
    settle(&mut ide);
    assert!(recovery_files(&f).is_empty());
}

#[test]
fn recovery_after_the_file_changed_opens_a_new_buffer() {
    let f = fixture();
    let path = f.root.join("src/a.rs");
    {
        let mut ide = ide(&f);
        let a = ide.open_file(&path).unwrap();
        ide.edit(a, EditCommand::Type("mine ".into()));
        settle(&mut ide);
        ide.abandon_for_tests();
    }
    fs::write(&path, "fn a() { changed(); }\n").unwrap();
    let mut ide = ide(&f);
    let key = ide.recoverable()[0].key.clone();
    let id = ide.recover(&key).unwrap();
    let doc = ide.document(id).unwrap();
    assert!(doc.untitled, "must be saved with Save As");
    assert_eq!(doc.text.text(), "mine fn a() {}\n");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "fn a() { changed(); }\n"
    );
}

#[test]
fn snapshots_go_when_changes_are_saved_undone_or_discarded() {
    let f = fixture();
    let mut ide = ide(&f);
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    ide.edit(a, EditCommand::Type("x".into()));
    settle(&mut ide);
    assert!(!recovery_files(&f).is_empty());
    ide.undo(a);
    settle(&mut ide);
    assert!(recovery_files(&f).is_empty(), "clean again");

    ide.edit(a, EditCommand::Type("y".into()));
    settle(&mut ide);
    assert!(!recovery_files(&f).is_empty());
    ide.close_document(a, true).unwrap();
    settle(&mut ide);
    assert!(recovery_files(&f).is_empty(), "discarded");

    let untitled = ide.new_untitled();
    ide.edit(untitled, EditCommand::Type("draft".into()));
    settle(&mut ide);
    ide.abandon_for_tests();
    let restarted = ide_with(&f, limits());
    assert!(restarted.recoverable().iter().any(|b| b.untitled));
}

#[test]
fn the_store_is_bounded() {
    let f = fixture();
    {
        let mut ide = ide(&f);
        for name in ["a.rs", "b.rs", "c.rs"] {
            let path = f.root.join(name);
            fs::write(&path, "x\n").unwrap();
            let id = ide.open_file(&path).unwrap();
            ide.edit(id, EditCommand::Type("y".into()));
        }
        settle(&mut ide);
        assert_eq!(recovery_files(&f).len(), 3);
        ide.abandon_for_tests();
    }
    let ide = ide_with(
        &f,
        RecoveryLimits {
            max_entries: 1,
            ..limits()
        },
    );
    assert_eq!(ide.recoverable().len(), 1);
    assert_eq!(recovery_files(&f).len(), 1);
    drop(ide);
    let ide = ide_with(
        &f,
        RecoveryLimits {
            max_age: Duration::ZERO,
            ..limits()
        },
    );
    // Saved within this second is not older than zero seconds; age is
    // whole seconds, so wait for the clock to pass.
    drop(ide);
    std::thread::sleep(Duration::from_millis(1100));
    let ide = ide_with(
        &f,
        RecoveryLimits {
            max_age: Duration::ZERO,
            ..limits()
        },
    );
    assert!(ide.recoverable().is_empty());
    assert!(recovery_files(&f).is_empty());
}

fn notices(ide: &mut Ide) -> Vec<String> {
    ide.take_notices()
        .into_iter()
        .map(|n| format!("{n:?}"))
        .collect()
}

#[test]
fn a_discard_after_a_write_never_leaves_the_snapshot_behind() {
    // Writes and removals of one record are serialised: the removal waits
    // for the write in flight, so a slow worker cannot resurrect it.
    let f = fixture();
    let mut options = IdeOptions::new(ConfigPaths::at(&f.config));
    options.recovery = limits();
    options.background.workers = 4;
    let mut ide = Ide::new(options);
    ide.open_workspace(&f.root).unwrap();
    for round in 0..20 {
        let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
        ide.edit(a, EditCommand::Type(format!("{round}")));
        ide.poll(Instant::now()); // write submitted
        ide.close_document(a, true).unwrap(); // removal requested at once
        settle(&mut ide);
        assert!(recovery_files(&f).is_empty(), "round {round}");
    }
}

#[test]
fn two_instances_keep_their_own_snapshots_of_the_same_file() {
    let f = fixture();
    let path = f.root.join("src/a.rs");
    let mut first = ide(&f);
    let mut second = ide(&f);
    let a1 = first.open_file(&path).unwrap();
    let a2 = second.open_file(&path).unwrap();
    first.edit(a1, EditCommand::Type("first ".into()));
    second.edit(a2, EditCommand::Type("second ".into()));
    settle(&mut first);
    settle(&mut second);
    assert_eq!(recovery_files(&f).len(), 2, "one record per instance");
    // A running instance's snapshot is not offered elsewhere.
    let third = ide(&f);
    assert!(third.recoverable().is_empty());
    drop(third);
    // Discarding in one instance leaves the other's copy alone.
    second.close_document(a2, true).unwrap();
    settle(&mut second);
    assert_eq!(recovery_files(&f).len(), 1);
    // Once the first instance is gone its copy is offered.
    first.abandon_for_tests();
    let mut restarted = ide(&f);
    let key = restarted.recoverable()[0].key.clone();
    let id = restarted.recover(&key).unwrap();
    assert_eq!(
        restarted.document(id).unwrap().text.text(),
        "first fn a() {}\n"
    );
}

#[test]
fn a_failed_snapshot_is_reported_and_retried() {
    let f = fixture();
    let mut ide = ide(&f);
    let store = f.config.join("recovery");
    fs::remove_dir_all(&store).unwrap();
    fs::write(&store, "not a folder").unwrap();
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    ide.edit(a, EditCommand::Type("x".into()));
    let mut reported: Vec<String> = settle(&mut ide).iter().map(|e| format!("{e:?}")).collect();
    reported.extend(notices(&mut ide));
    assert!(
        reported.iter().any(|n| n.contains("could not back up")),
        "{reported:?}"
    );
    fs::remove_file(&store).unwrap();
    settle(&mut ide);
    assert_eq!(recovery_files(&f).len(), 1, "retried");
}

#[test]
fn damaged_and_legacy_snapshots_are_handled() {
    let f = fixture();
    let path = f.root.join("src/a.rs");
    {
        let mut ide = ide(&f);
        let a = ide.open_file(&path).unwrap();
        ide.edit(a, EditCommand::Type("mine ".into()));
        settle(&mut ide);
        ide.abandon_for_tests();
    }
    // Corrupt the text after the header: offered, but refused on recovery.
    let record = recovery_files(&f).pop().unwrap();
    let mut bytes = fs::read(&record).unwrap();
    let last = bytes.len() - 2;
    bytes[last] ^= 0x20;
    fs::write(&record, bytes).unwrap();
    let mut damaged = ide(&f);
    let key = damaged.recoverable()[0].key.clone();
    let err = damaged.recover(&key).unwrap_err();
    assert!(err.contains("damaged"), "{err}");
    damaged.discard_recovery(&key);
    drop(damaged);

    // A snapshot from the previous format is still recovered.
    let store = f.config.join("recovery");
    fs::write(store.join("legacy.txt"), "legacy text").unwrap();
    fs::write(
        store.join("legacy.toml"),
        format!(
            "version = 1\nworkspace = {:?}\npath = {:?}\nuntitled = false\nsaved_at = 1\n",
            f.root.to_str().unwrap(),
            path.to_str().unwrap()
        )
        .replace("saved_at = 1", &format!("saved_at = {}", now_secs())),
    )
    .unwrap();
    let mut ide = ide(&f);
    assert_eq!(ide.recoverable().len(), 1);
    let id = ide.recover("legacy").unwrap();
    assert_eq!(ide.document(id).unwrap().text.text(), "legacy text");
    assert!(!store.join("legacy.toml").exists() && !store.join("legacy.txt").exists());
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn the_store_stops_growing_at_its_byte_limit_and_says_so() {
    let f = fixture();
    let mut ide = ide_with(
        &f,
        RecoveryLimits {
            max_total_bytes: 16,
            ..limits()
        },
    );
    let a = ide.open_file(&f.root.join("src/a.rs")).unwrap();
    ide.edit(a, EditCommand::Type("a much longer line of text".into()));
    let mut reported: Vec<String> = settle(&mut ide).iter().map(|e| format!("{e:?}")).collect();
    reported.extend(notices(&mut ide));
    assert!(recovery_files(&f).is_empty());
    assert!(
        reported.iter().any(|n| n.contains("store is full")),
        "{reported:?}"
    );
}

#[test]
fn moving_or_deleting_a_file_waits_for_its_save() {
    let f = fixture();
    let mut ide = ide(&f);
    let path = f.root.join("src/a.rs");
    let a = ide.open_file(&path).unwrap();
    ide.edit(a, EditCommand::Type("x".into()));
    ide.save_async(a).unwrap();
    assert!(matches!(
        ide.save(a),
        Err(ide_core::documents::SaveError::InProgress { .. })
    ));
    assert!(matches!(
        ide.rename_path(&path, "b.rs"),
        Err(FileOpError::Saving(_))
    ));
    assert!(matches!(
        ide.delete_path(&f.root.join("src"), true),
        Err(FileOpError::Saving(_))
    ));
    settle(&mut ide);
    assert!(!ide.document(a).unwrap().is_dirty());
    ide.rename_path(&path, "b.rs").unwrap();
    settle(&mut ide);
    assert!(!path.exists() && f.root.join("src/b.rs").exists());
}
