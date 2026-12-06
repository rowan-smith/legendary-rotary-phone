//! Agent listings and searches run on the background scan pool: bounded
//! (deep empty trees, long lines, byte and match limits), cancellable while
//! pending, dropped when the workspace or its permissions change, and never
//! holding the workers that open and save documents or the thread that
//! edits.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ide_core::ai::ToolCall;
use ide_core::ai::tools::{
    ToolError, ToolErrorKind, ToolHost, ToolOutput, ToolRegistry, ToolStart,
};
use ide_core::ai_tools::{AgentTools, ToolSession};
use ide_core::config::ConfigPaths;
use ide_core::text::EditCommand;
use ide_core::{Ide, IdeEvent, IdeOptions};
use serde_json::{Value, json};

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    ide: Ide,
}

fn fixture(build: impl FnOnce(&std::path::Path)) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn needle() {}\n").unwrap();
    build(&root);
    let mut ide = Ide::new(IdeOptions::new(ConfigPaths::at(dir.path().join("config"))));
    ide.open_workspace(&root).unwrap();
    let root = ide.workspace().unwrap().root().to_path_buf();
    Fixture {
        _dir: dir,
        root,
        ide,
    }
}

fn start(
    s: &mut ToolSession<'_>,
    id: u64,
    name: &str,
    args: Value,
) -> Result<ToolStart, ToolError> {
    let tools = ToolRegistry::builtin();
    let (def, input) = tools.parse(&ToolCall {
        id: format!("c{id}"),
        name: name.into(),
        arguments: args,
    })?;
    s.start_tool(id, &input, &def.limits, None)
}

fn finish(s: &mut ToolSession<'_>, id: u64) -> Result<ToolOutput, ToolError> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        s.ide.wait_for_background(Duration::from_millis(20));
        if let Some(result) = s.poll_tool(id) {
            return result;
        }
        assert!(Instant::now() < deadline, "the scan never finished");
    }
}

fn run(s: &mut ToolSession<'_>, id: u64, name: &str, args: Value) -> Result<ToolOutput, ToolError> {
    match start(s, id, name, args)? {
        ToolStart::Pending => finish(s, id),
        ToolStart::Done(output) => Ok(output),
    }
}

const LIST: &str = "axiom__list_files__v1";
const SEARCH: &str = "axiom__search_text__v1";

#[test]
fn listing_and_search_are_scans_bounded_by_depth_lines_and_output() {
    let f = fixture(|root| {
        // A deep tree of empty folders, past the depth limit.
        let mut deep = root.join("deep");
        for n in 0..40 {
            deep = deep.join(format!("d{n}"));
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("unreachable.rs"), "needle").unwrap();
        // One very long line with a match in the middle.
        let long = format!("{}needle{}\n", "a".repeat(100_000), "b".repeat(100_000));
        fs::write(root.join("src/long.rs"), long).unwrap();
    });
    let mut f = f;
    let mut tools = AgentTools::new("m");
    let mut s = ToolSession {
        ide: &mut f.ide,
        tools: &mut tools,
    };
    assert!(matches!(
        start(&mut s, 1, LIST, json!({})),
        Ok(ToolStart::Pending)
    ));
    let listed = finish(&mut s, 1).unwrap();
    assert!(listed.content.contains("src/lib.rs"), "{}", listed.content);
    assert!(
        !listed.content.contains("unreachable"),
        "past the depth limit"
    );
    assert!(listed.truncated, "the depth limit is reported");

    let found = run(&mut s, 2, SEARCH, json!({"query": "needle"})).unwrap();
    let long_hit = found
        .content
        .lines()
        .find(|l| l.starts_with("src/long.rs:1:"))
        .expect("the long line matches");
    assert!(long_hit.chars().count() < 260, "the preview is capped");
    assert!(found.content.contains("src/lib.rs:1:"));
    assert!(found.content.len() <= 64 * 1024);
}

#[test]
fn search_reads_open_documents_as_edited() {
    let mut f = fixture(|_| {});
    let lib = f.ide.open_file(&f.root.join("src/lib.rs")).unwrap();
    f.ide
        .edit(lib, EditCommand::Type("// unsaved_marker\n".into()));
    let mut tools = AgentTools::new("m");
    let mut s = ToolSession {
        ide: &mut f.ide,
        tools: &mut tools,
    };
    let found = run(&mut s, 1, SEARCH, json!({"query": "unsaved_marker"})).unwrap();
    assert!(found.content.contains("src/lib.rs:1:"), "{}", found.content);
}

#[test]
fn a_busy_scan_pool_never_holds_opens_saves_or_editing() {
    let mut f = fixture(|root| {
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    });
    let lib = f.ide.open_file(&f.root.join("src/lib.rs")).unwrap();
    // A slow scan holds the only scan worker.
    f.ide.occupy_scans_for_test(Duration::from_millis(1500));
    let mut tools = AgentTools::new("m");
    let mut s = ToolSession {
        ide: &mut f.ide,
        tools: &mut tools,
    };
    let started = Instant::now();
    assert!(matches!(
        start(&mut s, 1, SEARCH, json!({"query": "needle"})),
        Ok(ToolStart::Pending)
    ));
    // Opening and saving use the file-work pool, and editing never waits.
    s.ide
        .open_file_async(&s.ide.workspace().unwrap().root().join("src/main.rs"))
        .unwrap();
    s.ide.edit(lib, EditCommand::Type("x".into()));
    s.ide.save_async(lib).unwrap();
    let mut saved = false;
    let mut opened = false;
    while !(saved && opened) {
        for event in s.ide.wait_for_background(Duration::from_millis(20)) {
            saved |= event == IdeEvent::Saved(lib);
            opened |= matches!(event, IdeEvent::Navigate { .. });
        }
        assert!(
            started.elapsed() < Duration::from_millis(1200),
            "file work waited for the scan pool"
        );
    }
    assert!(s.poll_tool(1).is_none(), "the search is still queued");
    assert_eq!(s.ide.agent_scans_running(), 1);
    // Cancelling while pending: nothing is delivered later.
    s.cancel_tool(1);
    assert_eq!(s.ide.agent_scans_running(), 0);
    s.ide.wait_for_background(Duration::from_secs(5));
    s.ide.wait_for_background(Duration::from_millis(100));
    assert!(s.poll_tool(1).is_none());
}

#[test]
fn revoking_sharing_or_switching_folders_makes_a_pending_scan_stale() {
    let mut f = fixture(|_| {});
    let other = tempfile::tempdir().unwrap();
    f.ide.occupy_scans_for_test(Duration::from_millis(300));
    let mut tools = AgentTools::new("m");
    let mut s = ToolSession {
        ide: &mut f.ide,
        tools: &mut tools,
    };
    assert!(matches!(
        start(&mut s, 1, LIST, json!({})),
        Ok(ToolStart::Pending)
    ));
    s.ide.set_workspace_sharing(false).unwrap();
    let err = finish(&mut s, 1).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Stale, "{err:?}");
    s.ide.set_workspace_sharing(true).unwrap();

    assert!(matches!(
        start(&mut s, 2, LIST, json!({})),
        Ok(ToolStart::Pending)
    ));
    s.ide.open_workspace(other.path()).unwrap();
    let err = finish(&mut s, 2).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Stale, "{err:?}");
    // Late worker results for those calls are discarded.
    s.ide.wait_for_background(Duration::from_secs(2));
    assert!(s.poll_tool(1).is_none() && s.poll_tool(2).is_none());
    assert_eq!(s.ide.agent_scans_running(), 0);
}
