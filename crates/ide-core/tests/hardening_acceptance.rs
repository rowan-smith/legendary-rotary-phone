//! Phase 2 hardening acceptance: one session walks through the hardened
//! paths together (nested restricted folder, AI context and agent tools,
//! external change during an edit, crash recovery, language-server crash,
//! a running task, trust revocation and folder switch) and checks that
//! nothing outside the allowed scope is shared, nothing runs without
//! trust, no buffer is lost and nothing is left running. Uses the fake
//! language server and fake process; no network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use ide_core::ai::ToolCall;
use ide_core::ai::host::{AiHost, ContextRequest, HostError};
use ide_core::ai::tools::{ToolHost, ToolRegistry, ToolStart};
use ide_core::ai_tools::{AgentTools, ToolSession};
use ide_core::config::ConfigPaths;
use ide_core::documents::SaveError;
use ide_core::languages::LanguageId;
use ide_core::languages::lsp::ServerConfig;
use ide_core::languages::provider::TaskAction;
use ide_core::tasks::{RunState, TaskCommand, TaskConfig};
use ide_core::text::{EditCommand, Selection};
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

fn options(config: &Path) -> IdeOptions {
    let mut options = IdeOptions::new(ConfigPaths::at(config));
    options.server_overrides = vec![(
        LanguageId::new("rust"),
        Some(ServerConfig {
            id: "fake".into(),
            command: built("ide-languages", "ide-fake-lsp"),
            args: Vec::new(),
            settings: None,
        }),
    )];
    options
}

fn until(ide: &mut Ide, what: &str, mut done: impl FnMut(&mut Ide) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        ide.poll(Instant::now());
        ide.wait_for_background(Duration::from_millis(10));
        if done(ide) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
    }
}

/// Run one agent tool to completion (listing and search finish on the
/// scan pool).
fn tool(ide: &mut Ide, id: u64, name: &str, args: serde_json::Value) -> Result<String, String> {
    let mut tools = AgentTools::new("m");
    let mut session = ToolSession {
        ide,
        tools: &mut tools,
    };
    let registry = ToolRegistry::builtin();
    let (def, input) = registry
        .parse(&ToolCall {
            id: format!("c{id}"),
            name: name.into(),
            arguments: args,
        })
        .map_err(|e| format!("{e:?}"))?;
    let started = ToolHost::start_tool(&mut session, id, &input, &def.limits, None);
    let result = match started {
        Ok(ToolStart::Pending) => {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                session.ide.wait_for_background(Duration::from_millis(20));
                if let Some(result) = ToolHost::poll_tool(&mut session, id) {
                    break result.map(ToolStart::Done);
                }
                assert!(Instant::now() < deadline, "{name}: never finished");
            }
        }
        other => other,
    };
    match result {
        Ok(ToolStart::Done(output)) => Ok(output.content),
        other => Err(format!("{other:?}")),
    }
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    // Not a zombie and not gone.
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| {
            !s.rsplit(')')
                .next()
                .unwrap_or("")
                .trim_start()
                .starts_with('Z')
        })
        .unwrap_or_else(|_| {
            !cfg!(target_os = "linux")
                && Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
        })
}

#[test]
fn hardened_paths_hold_together_in_one_session() {
    let dir = tempfile::tempdir().unwrap();
    let base = ide_core::workspace::canonicalize(dir.path()).unwrap();
    let root = base.join("work");
    let child = root.join("child");
    let outside = base.join("outside");
    let config = base.join("config");
    // The project is a sibling of the restricted folder, so its server
    // may start (a server whose root contains the restricted folder would
    // not: see nested_trust.rs).
    for d in [&child, &root.join("app/src"), &outside] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(root.join("app/Cargo.toml"), "[package]\nname = \"w\"\n").unwrap();
    fs::write(root.join("app/src/main.rs"), "fn main() {\n    run();\n}\n").unwrap();
    fs::write(root.join(".env"), "API_TOKEN=env_canary\n").unwrap();
    fs::write(child.join("private.rs"), "fn child_canary() {}\n").unwrap();
    fs::write(outside.join("secret.rs"), "fn outside_canary() {}\n").unwrap();

    let mut ide = Ide::new(options(&config));
    // The nested folder is restricted and does not share; the parent is
    // trusted.
    ide.open_workspace(&child).unwrap();
    ide.set_workspace_trust(false).unwrap();
    ide.set_workspace_sharing(false).unwrap();
    ide.open_workspace(&root).unwrap();
    ide.set_workspace_trust(true).unwrap();

    // ---- AI context: secrets, the restricted child and outside refused --
    let main = ide.open_file(&root.join("app/src/main.rs")).unwrap();
    for (path, why) in [
        (root.join(".env"), "secret"),
        (child.join("private.rs"), "denied"),
        (outside.join("secret.rs"), "outside"),
    ] {
        let refused = ide.ai_context(&ContextRequest::File { path: path.clone() });
        assert!(refused.is_err(), "{why}: {refused:?}");
        if why == "denied" {
            assert!(matches!(refused, Err(HostError::Denied(_))), "{refused:?}");
        }
    }
    let shared = ide
        .ai_context(&ContextRequest::Document {
            document: main.as_u64(),
            around_line: None,
        })
        .unwrap();
    assert!(shared.text.contains("fn main"));

    // ---- Agent tools stay inside what may be shared ---------------------
    let listing = tool(&mut ide, 1, "axiom__list_files__v1", serde_json::json!({})).unwrap();
    assert!(listing.contains("main.rs"), "{listing}");
    let search = tool(
        &mut ide,
        2,
        "axiom__search_text__v1",
        serde_json::json!({"query": "canary"}),
    )
    .unwrap();
    for (text, what) in [(&listing, "listing"), (&search, "search")] {
        for leak in ["child_canary", "outside_canary", "env_canary", "private.rs"] {
            assert!(!text.contains(leak), "{what} leaked {leak}: {text}");
        }
    }
    for (id, args) in [
        (3, serde_json::json!({"path": "../outside/secret.rs"})),
        (4, serde_json::json!({"path": "child/private.rs"})),
        (5, serde_json::json!({"path": ".env"})),
    ] {
        let read = tool(&mut ide, id, "axiom__read_range__v1", args.clone());
        assert!(
            read.as_ref().is_err() || !read.as_ref().unwrap().contains("canary"),
            "{args}: {read:?}"
        );
    }

    // ---- Language server: starts when trusted, restarts after a crash ---
    until(&mut ide, "server start", |ide| {
        !ide.service_pids().is_empty()
    });
    #[cfg(unix)]
    {
        let first = ide.service_pids()[0];
        Command::new("kill")
            .args(["-9", &first.to_string()])
            .status()
            .unwrap();
        until(&mut ide, "server restart", |ide| {
            ide.service_pids().first().is_some_and(|p| *p != first)
        });
    }

    // ---- External change while editing: the buffer is never lost ------
    ide.set_selection(main, Selection::caret(0));
    ide.edit(main, EditCommand::Type("// mine\n".into()));
    fs::write(root.join("app/src/main.rs"), "fn main() { theirs(); }\n").unwrap();
    let err = ide.save(main).unwrap_err();
    assert!(matches!(err, SaveError::Conflict { .. }), "{err:?}");
    assert!(
        ide.document(main)
            .unwrap()
            .text
            .text()
            .starts_with("// mine\n")
    );
    assert_eq!(
        fs::read_to_string(root.join("app/src/main.rs")).unwrap(),
        "fn main() { theirs(); }\n",
        "the other program's version is kept"
    );

    // ---- A running task, then trust revoked: everything stops ----------
    let mut task = TaskConfig::custom(
        "tree",
        TaskAction::Run,
        built("ide-process", "ide-fake-proc").to_string_lossy(),
    );
    if let TaskCommand::Custom { args, .. } = &mut task.command {
        *args = vec!["tree".into()];
    }
    // Started at the folder root it could reach the restricted folder.
    let mut at_root = task.clone();
    at_root.label = "tree at root".into();
    let at_root = ide.add_custom_task(at_root).unwrap();
    let refused = ide.run_task(&at_root).unwrap_err();
    assert!(refused.contains("restricted"), "{refused}");
    task.cwd = Some(PathBuf::from("app"));
    let task = ide.add_custom_task(task).unwrap();
    let run = ide.run_task(&task).unwrap();
    let mut pids = Vec::new();
    until(&mut ide, "task output", |ide| {
        let out = ide
            .task_output(run, ide_core::languages::provider::OutputStream::Stdout)
            .unwrap_or_default();
        if let Some(line) = out.lines().find(|l| l.starts_with("pids ")) {
            pids = line[5..]
                .split_whitespace()
                .filter_map(|p| p.parse::<u32>().ok())
                .collect();
        }
        pids.len() == 2
    });
    let servers = ide.service_pids();
    ide.set_workspace_trust(false).unwrap();
    until(&mut ide, "revocation", |ide| {
        ide.service_pids().is_empty() && !ide.task_run(run).unwrap().state.is_active()
    });
    assert!(
        matches!(ide.task_run(run).unwrap().state, RunState::Failed(ref m) if m.contains("trust")),
        "{:?}",
        ide.task_run(run).unwrap().state
    );
    #[cfg(unix)]
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        while pids.iter().chain(&servers).any(|p| alive(*p)) {
            assert!(
                Instant::now() < deadline,
                "left running: {pids:?} {servers:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    // Restricted now: nothing starts again, and the edit is still there.
    let spawned = ide.services_spawned();
    assert!(ide.run_task(&task).is_err());
    for _ in 0..20 {
        ide.poll(Instant::now());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(ide.services_spawned(), spawned);
    assert!(
        ide.document(main)
            .unwrap()
            .text
            .text()
            .starts_with("// mine\n")
    );

    // ---- Crash: the unsaved edit is offered back, disk untouched -------
    // Let the recovery write for the edit finish.
    until(&mut ide, "recovery write", |ide| {
        ide.background_bytes().0 == 0
    });
    ide.wait_for_background(Duration::from_millis(500));
    ide.abandon_for_tests();
    let mut ide = Ide::new(options(&config));
    ide.open_workspace(&root).unwrap();
    let offered = ide.recoverable().to_vec();
    assert_eq!(offered.len(), 1, "{offered:?}");
    let recovered = ide.recover(&offered[0].key).unwrap();
    assert!(
        ide.document(recovered)
            .unwrap()
            .text
            .text()
            .starts_with("// mine\n")
    );
    assert_eq!(
        fs::read_to_string(root.join("app/src/main.rs")).unwrap(),
        "fn main() { theirs(); }\n"
    );
    // Restricted after the restart too.
    for _ in 0..20 {
        ide.poll(Instant::now());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ide.service_pids().is_empty());

    // ---- Switching folders leaves nothing behind -----------------------
    // Not while the recovered edit is unsaved.
    assert!(ide.open_workspace(&outside).is_err());
    assert!(ide.document(recovered).is_some());
    ide.close_document(recovered, true).unwrap();
    ide.open_workspace(&outside).unwrap();
    assert!(ide.service_pids().is_empty());
    assert_eq!(ide.agent_scans_running(), 0);
    ide.shutdown();
}
