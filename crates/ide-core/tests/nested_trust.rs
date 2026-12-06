//! Trust at the actual scope of work: a restricted folder nested in a
//! trusted one (and the inverse), checked where processes start and where
//! content is shared, not only for the open root. Uses the fake process
//! and the fake language server; asserts that nothing starts.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use ide_core::ai::host::{AiHost, ContextRequest, HostError};
use ide_core::config::ConfigPaths;
use ide_core::languages::LanguageId;
use ide_core::languages::lsp::ServerConfig;
use ide_core::languages::provider::TaskAction;
use ide_core::tasks::{RunState, TaskCommand, TaskConfig};
use ide_core::trust::Permission;
use ide_core::{Ide, IdeOptions};

fn built(package: &str, bin: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    let path = dir.join(format!("{bin}{}", std::env::consts::EXE_SUFFIX));
    if !path.exists() {
        let status = Command::new(env!("CARGO"))
            .args(["build", "-p", package, "--bin", bin])
            .status()
            .unwrap();
        assert!(status.success());
    }
    path
}

struct Fixture {
    _dir: tempfile::TempDir,
    /// The open (parent) folder.
    root: PathBuf,
    /// A project folder inside it.
    child: PathBuf,
    ide: Ide,
}

/// `parent` and `child` are the execution decisions made before the
/// parent is opened again; the child's sharing is turned off whenever its
/// execution is denied.
fn fixture(parent: bool, child: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = ide_core::workspace::canonicalize(dir.path()).unwrap();
    let root = base.join("work");
    let child_dir = root.join("child");
    let sibling = root.join("sibling");
    fs::create_dir_all(&child_dir).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    fs::write(child_dir.join("private.rs"), "fn child_canary() {}\n").unwrap();
    fs::write(sibling.join("open.rs"), "fn sibling() {}\n").unwrap();
    fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
    let mut options = IdeOptions::new(ConfigPaths::at(base.join("config")));
    options.server_overrides = vec![(
        LanguageId::new("rust"),
        Some(ServerConfig {
            id: "fake".into(),
            command: built("ide-languages", "ide-fake-lsp"),
            args: Vec::new(),
            settings: None,
        }),
    )];
    let mut ide = Ide::new(options);
    ide.open_workspace(&child_dir).unwrap();
    ide.set_workspace_trust(child).unwrap();
    ide.set_workspace_sharing(child).unwrap();
    ide.open_workspace(&root).unwrap();
    ide.set_workspace_trust(parent).unwrap();
    Fixture {
        _dir: dir,
        root,
        child: child_dir,
        ide,
    }
}

fn custom_task(ide: &mut Ide, cwd: Option<&str>) -> ide_core::tasks::TaskId {
    let mut config = TaskConfig::custom(
        "probe",
        TaskAction::Run,
        built("ide-process", "ide-fake-proc").to_string_lossy(),
    );
    if let TaskCommand::Custom { args, .. } = &mut config.command {
        *args = vec!["--stdout".into(), "ran".into()];
    }
    config.cwd = cwd.map(PathBuf::from);
    ide.add_custom_task(config).unwrap()
}

fn settle(ide: &mut Ide) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        ide.poll(Instant::now());
        ide.wait_for_background(Duration::from_millis(20));
    }
}

#[test]
fn a_restricted_child_inside_a_trusted_parent_runs_nothing_that_reaches_it() {
    let mut f = fixture(true, false);
    // A sibling folder is not affected.
    assert!(
        f.ide
            .authorize_scope(Permission::WorkspaceExecution, &f.root.join("sibling"))
            .is_ok()
    );
    // Inside the child, or at a folder that contains it: refused.
    for scope in [f.child.clone(), f.root.clone()] {
        let err = f
            .ide
            .authorize_scope(Permission::WorkspaceExecution, &scope)
            .unwrap_err();
        assert!(err.contains("restricted"), "{err}");
    }
    // Tasks: refused before a process exists.
    for cwd in [Some("child"), None] {
        let task = custom_task(&mut f.ide, cwd);
        let err = f.ide.run_task(&task).unwrap_err();
        assert!(err.contains("restricted"), "{cwd:?}: {err}");
    }
    assert!(f.ide.task_runs().is_empty(), "no run was queued");
    // A terminal at the root could reach the child.
    assert!(f.ide.open_terminal(24, 80).is_err());
    // A language server would start at the root (no project here) and
    // could build or index the child: it does not start.
    let spawned = f.ide.services_spawned();
    let doc = f.ide.open_file(&f.root.join("main.rs")).unwrap();
    let child_doc = f.ide.open_file(&f.child.join("private.rs")).unwrap();
    settle(&mut f.ide);
    assert_eq!(
        f.ide.services_spawned(),
        spawned,
        "no language server started"
    );
    let _ = (doc, child_doc);
}

#[test]
fn an_alias_of_the_restricted_child_is_refused_at_launch() {
    let mut f = fixture(true, false);
    // A sibling folder is trusted; a link inside it leads to the child.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&f.child, f.root.join("sibling/alias")).unwrap();
        let task = custom_task(&mut f.ide, Some("sibling/alias"));
        // The configured folder looks fine; the resolved one is the child.
        let run = f.ide.run_task(&task).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let state = loop {
            f.ide.poll(Instant::now());
            let state = f.ide.task_run(run).unwrap().state;
            if !state.is_active() {
                break state;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        };
        match state {
            RunState::Failed(reason) => assert!(reason.contains("restricted"), "{reason}"),
            other => panic!("the task ran: {other:?}"),
        }
    }
}

#[test]
fn a_trusted_child_inside_a_restricted_parent_is_not_run_from_the_parent() {
    let mut f = fixture(false, true);
    let err = f
        .ide
        .authorize_scope(Permission::WorkspaceExecution, &f.child)
        .unwrap_err();
    assert!(err.contains("restricted"), "{err}");
    let task = custom_task(&mut f.ide, Some("child"));
    assert!(f.ide.run_task(&task).is_err());
    // Opened on its own, the child's grant applies.
    let child = f.child.clone();
    f.ide.open_workspace(&child).unwrap();
    assert!(
        f.ide
            .authorize_scope(Permission::WorkspaceExecution, &child)
            .is_ok()
    );
}

#[test]
fn content_of_a_child_with_sharing_off_is_never_shared() {
    let mut f = fixture(true, false);
    // The parent shares by default; the child turned sharing off.
    let shared = f
        .ide
        .ai_context(&ContextRequest::File {
            path: f.root.join("sibling/open.rs"),
        })
        .unwrap();
    assert!(shared.text.contains("sibling"));
    let refused = f.ide.ai_context(&ContextRequest::File {
        path: f.child.join("private.rs"),
    });
    assert!(matches!(refused, Err(HostError::Denied(_))), "{refused:?}");
    // An open document in the child is not shared either.
    let doc = f.ide.open_file(&f.child.join("private.rs")).unwrap();
    let refused = f.ide.ai_context(&ContextRequest::Document {
        document: doc.as_u64(),
        around_line: None,
    });
    assert!(matches!(refused, Err(HostError::Denied(_))), "{refused:?}");
    // Agent listing and search skip it.
    use ide_core::ai::ToolCall;
    use ide_core::ai::tools::{ToolRegistry, ToolStart};
    use ide_core::ai_tools::{AgentTools, ToolSession};
    let mut tools = AgentTools::new("m");
    let mut session = ToolSession {
        ide: &mut f.ide,
        tools: &mut tools,
    };
    let registry = ToolRegistry::builtin();
    for (id, name, args) in [
        (1, "axiom__list_files__v1", serde_json::json!({})),
        (
            2,
            "axiom__search_text__v1",
            serde_json::json!({"query": "canary"}),
        ),
    ] {
        let (def, input) = registry
            .parse(&ToolCall {
                id: format!("c{id}"),
                name: name.into(),
                arguments: args,
            })
            .unwrap();
        let started =
            ide_core::ai::tools::ToolHost::start_tool(&mut session, id, &input, &def.limits, None);
        // Listing and search run on the scan pool: wait for the result.
        let result = match started {
            Ok(ToolStart::Pending) => {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    session.ide.wait_for_background(Duration::from_millis(20));
                    if let Some(result) = ide_core::ai::tools::ToolHost::poll_tool(&mut session, id)
                    {
                        break result.map(ToolStart::Done);
                    }
                    assert!(Instant::now() < deadline, "{name}: never finished");
                }
            }
            other => other,
        };
        match result {
            Ok(ToolStart::Done(output)) => {
                assert!(
                    !output.content.contains("child"),
                    "{name}: {}",
                    output.content
                );
                assert!(
                    !output.content.contains("canary"),
                    "{name}: {}",
                    output.content
                );
            }
            other => panic!("{name}: {other:?}"),
        }
    }
    let (def, input) = registry
        .parse(&ToolCall {
            id: "c3".into(),
            name: "axiom__list_files__v1".into(),
            arguments: serde_json::json!({"folder": "child"}),
        })
        .unwrap();
    let err = ide_core::ai::tools::ToolHost::start_tool(&mut session, 3, &input, &def.limits, None);
    assert!(err.is_err(), "{err:?}");
}

/// Control for the first test: with nothing restricted, the same setup
/// does start a server, so "nothing started" there is meaningful.
#[test]
fn a_server_starts_when_nothing_below_is_restricted() {
    let mut f = fixture(true, true);
    let spawned = f.ide.services_spawned();
    f.ide.open_file(&f.root.join("main.rs")).unwrap();
    settle(&mut f.ide);
    assert!(f.ide.services_spawned() > spawned);
}
