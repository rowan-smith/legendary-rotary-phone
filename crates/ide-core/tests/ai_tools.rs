//! Agent tools hosted by the real editor core: canonical reads, refused
//! paths, proposals through the common review, configured tasks run only
//! with the approved plan (real child process), debugger snapshots, and a
//! whole agent run with a scripted model.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ide_core::ai::agent::{AgentLimits, AgentRun, AgentState};
use ide_core::ai::model::{Exchange, ModelRequest, StreamEvent};
use ide_core::ai::registry::{
    AiConfig, AiProviderId, AiRegistry, ClientFactory, ModelConfig, ModelId, ModelLimits,
    ProviderConfig, ProviderKind, Purpose, Route,
};
use ide_core::ai::service::{AiService, SchedulerLimits};
use ide_core::ai::tools::{
    ExecutionPlan, RunTask, ToolErrorKind, ToolHost, ToolInput, ToolRegistry, ToolStart,
};
use ide_core::ai::{
    AiError, AiProvider, CancelToken, ChatMessage, Endpoint, ModelCapabilities,
    ProviderDescription, ToolCall,
};
use ide_core::ai_tools::{AgentTools, ToolSession};
use ide_core::config::ConfigPaths;
use ide_core::languages::provider::TaskAction;
use ide_core::tasks::{TaskCommand, TaskConfig};
use ide_core::{Ide, IdeOptions};
use serde_json::{Value, json};

fn fake_proc() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    let path = dir.join(format!("ide-fake-proc{}", std::env::consts::EXE_SUFFIX));
    if !path.exists() {
        let status = Command::new(env!("CARGO"))
            .args(["build", "-p", "ide-process", "--bin", "ide-fake-proc"])
            .status()
            .unwrap();
        assert!(status.success());
    }
    path
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    ide: Ide,
}

const LIB: &str = "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n";

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("target/debug")).unwrap();
    fs::write(root.join("src/lib.rs"), LIB).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() { add(1, 2); }\n").unwrap();
    fs::write(root.join(".env"), "TOKEN=secret\n").unwrap();
    fs::write(root.join("target/debug/out.rs"), "add\n").unwrap();
    fs::write(dir.path().join("outside.rs"), "add outside\n").unwrap();
    let mut ide = Ide::new(IdeOptions::new(ConfigPaths::at(dir.path().join("config"))));
    ide.open_workspace(&root).unwrap();
    let root = ide.workspace().unwrap().root().to_path_buf();
    Fixture {
        _dir: dir,
        root,
        ide,
    }
}

fn registry() -> ToolRegistry {
    ToolRegistry::builtin()
}

fn call(
    session: &mut ToolSession<'_>,
    id: u64,
    name: &str,
    args: Value,
) -> Result<ToolStart, ide_core::ai::tools::ToolError> {
    let tools = registry();
    let (def, input) = tools.parse(&ToolCall {
        id: format!("c{id}"),
        name: name.into(),
        arguments: args,
    })?;
    let started = session.start_tool(id, &input, &def.limits, None);
    // Listings and searches run on the scan pool: wait for them here.
    if matches!(started, Ok(ToolStart::Pending))
        && matches!(input, ToolInput::ListFiles(_) | ToolInput::SearchText(_))
    {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            session
                .ide
                .wait_for_background(std::time::Duration::from_millis(20));
            if let Some(result) = session.poll_tool(id) {
                return result.map(ToolStart::Done);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the scan never finished"
            );
        }
    }
    started
}

fn done(result: Result<ToolStart, ide_core::ai::tools::ToolError>) -> String {
    match result {
        Ok(ToolStart::Done(output)) => output.content,
        other => panic!("{other:?}"),
    }
}

fn test_task(ide: &mut Ide, args: &[&str]) -> String {
    let mut config = TaskConfig::custom(
        "Unit tests",
        TaskAction::Test,
        fake_proc().to_string_lossy(),
    );
    if let TaskCommand::Custom { args: a, .. } = &mut config.command {
        *a = args.iter().map(|s| (*s).to_owned()).collect();
    }
    ide.add_custom_task(config).unwrap().0
}

#[test]
fn reads_lists_and_searches_stay_inside_the_workspace() {
    let mut f = fixture();
    let mut tools = AgentTools::new("m");
    let mut s = ToolSession {
        ide: &mut f.ide,
        tools: &mut tools,
    };
    let text = done(call(
        &mut s,
        1,
        "axiom__read_range__v1",
        json!({"path": "src/lib.rs", "start_line": 2, "end_line": 9}),
    ));
    assert!(text.starts_with("src/lib.rs (revision "), "{text}");
    assert!(text.contains("2:     a - b\n3: }\n") && !text.contains("1: pub fn"));

    let listed = done(call(&mut s, 2, "axiom__list_files__v1", json!({})));
    let files: Vec<&str> = listed.lines().collect();
    assert_eq!(
        files,
        vec!["src/lib.rs", "src/main.rs"],
        "no secrets or build output"
    );

    let hits = done(call(
        &mut s,
        3,
        "axiom__search_text__v1",
        json!({"query": "add"}),
    ));
    assert!(hits.contains("src/lib.rs:1:") && hits.contains("src/main.rs:1:"));
    assert!(
        !hits.contains("target") && !hits.contains("outside"),
        "{hits}"
    );

    let refused = |s: &mut ToolSession<'_>, path: &str| {
        call(
            s,
            9,
            "axiom__read_range__v1",
            json!({"path": path, "start_line": 1, "end_line": 1}),
        )
        .unwrap_err()
    };
    assert_eq!(refused(&mut s, ".env").kind, ToolErrorKind::Unavailable);
    assert_eq!(
        refused(&mut s, "../outside.rs").kind,
        ToolErrorKind::InvalidInput
    );
    assert_eq!(
        refused(&mut s, "missing.rs").kind,
        ToolErrorKind::Unavailable
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            s.ide
                .workspace()
                .unwrap()
                .root()
                .parent()
                .unwrap()
                .join("outside.rs"),
            s.ide.workspace().unwrap().root().join("src/link.rs"),
        )
        .unwrap();
        assert!(refused(&mut s, "src/link.rs").message.contains("outside"));
        let listed = done(call(
            &mut s,
            4,
            "axiom__list_files__v1",
            json!({"folder": "src"}),
        ));
        assert!(!listed.contains("link.rs"), "links are not followed");
        // A linked folder leading outside (synthetic canary) is refused
        // for reading, listing and searching.
        let root = s.ide.workspace().unwrap().root().to_path_buf();
        std::os::unix::fs::symlink(root.parent().unwrap(), root.join("src/ext")).unwrap();
        assert!(
            refused(&mut s, "src/ext/outside.rs")
                .message
                .contains("link")
        );
        let err = call(
            &mut s,
            6,
            "axiom__list_files__v1",
            json!({"folder": "src/ext"}),
        )
        .unwrap_err();
        assert_eq!(err.kind, ToolErrorKind::Denied);
        let hits = done(call(
            &mut s,
            7,
            "axiom__search_text__v1",
            json!({"query": "add outside"}),
        ));
        assert!(hits.contains("No matches"), "{hits}");
    }

    // Revoking sharing refuses every tool.
    s.ide.set_workspace_sharing(false).unwrap();
    let err = call(&mut s, 5, "axiom__list_files__v1", json!({})).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Denied);
}

#[test]
fn agent_tools_honour_the_users_ai_exclusions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir_all(root.join("src/Private")).unwrap();
    fs::write(root.join("src/lib.rs"), "fn add() {}\n").unwrap();
    fs::write(
        root.join("src/Private/keys.rs"),
        "fn add_private_canary() {}\n",
    )
    .unwrap();
    fs::write(root.join("src/cache.SQLITE"), "add sqlite_canary\n").unwrap();
    let config = dir.path().join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("settings.toml"),
        "[ai]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\nexclude = [\"private/\", \"*.sqlite\"]\n",
    )
    .unwrap();
    let mut ide = Ide::new(IdeOptions::new(ConfigPaths::at(&config)));
    ide.open_workspace(&root).unwrap();
    let mut tools = AgentTools::new("m");
    let mut s = ToolSession {
        ide: &mut ide,
        tools: &mut tools,
    };
    let listed = done(call(&mut s, 1, "axiom__list_files__v1", json!({})));
    assert_eq!(
        listed.lines().collect::<Vec<_>>(),
        vec!["src/lib.rs"],
        "{listed}"
    );
    let hits = done(call(
        &mut s,
        2,
        "axiom__search_text__v1",
        json!({"query": "add"}),
    ));
    assert!(hits.contains("src/lib.rs:1:"), "{hits}");
    assert!(!hits.contains("canary"), "{hits}");
    for path in [
        "src/private/keys.rs",
        "src/Private/keys.rs",
        "src/cache.SQLITE",
    ] {
        let err = call(
            &mut s,
            3,
            "axiom__read_range__v1",
            json!({"path": path, "start_line": 1, "end_line": 1}),
        )
        .unwrap_err();
        assert!(err.message.contains("excluded from AI"), "{path}: {err:?}");
    }
}

#[test]
fn proposals_wait_for_review_and_only_cover_what_was_read() {
    let mut f = fixture();
    let mut tools = AgentTools::new("local/m");
    let mut s = ToolSession {
        ide: &mut f.ide,
        tools: &mut tools,
    };
    let plan = |revision: &str, path: &str| {
        json!({"explanation": "fix add", "changes": [{"path": path, "revision": revision,
            "edits": [{"start_line": 2, "end_line": 2, "old_text": "    a - b\n", "new_text": "    a + b\n"}]}]})
    };
    // Not read yet: refused.
    let err = call(
        &mut s,
        1,
        "axiom__propose_edit__v1",
        plan("1", "src/lib.rs"),
    )
    .unwrap_err();
    assert!(err.message.contains("not shared"), "{err}");
    let read = done(call(
        &mut s,
        2,
        "axiom__read_range__v1",
        json!({"path": "src/lib.rs", "start_line": 1, "end_line": 3}),
    ));
    let revision = read
        .split("revision ")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(
        call(
            &mut s,
            3,
            "axiom__propose_edit__v1",
            plan(&revision, "src/lib.rs")
        )
        .unwrap(),
        ToolStart::Pending
    );
    assert_eq!(s.poll_tool(3), None, "waits for the user");
    let (id, proposal) = s.tools.proposal_for_review().unwrap();
    assert_eq!(id, 3);
    let proposal = proposal.clone();
    assert_eq!(
        fs::read_to_string(f.root.join("src/lib.rs")).unwrap(),
        LIB,
        "nothing written"
    );
    s.ide.apply_proposal(&proposal, &|_, _| true).unwrap();
    s.tools.resolve_proposal(3, Ok(vec!["src/lib.rs".into()]));
    let output = s.poll_tool(3).unwrap().unwrap();
    assert!(output.content.contains("applied"));
    assert_eq!(output.files, vec!["src/lib.rs"]);
}

#[test]
fn configured_tasks_run_only_as_approved_and_report_actual_results() {
    let mut f = fixture();
    f.ide.set_workspace_trust(true).unwrap();
    let id = test_task(
        &mut f.ide,
        &[
            "script",
            "out:running 3 tests",
            "err:test add ... FAILED",
            "exit:101",
        ],
    );
    let mut run_config =
        TaskConfig::custom("Run app", TaskAction::Run, fake_proc().to_string_lossy());
    run_config.extra_args = Vec::new();
    let run_id = f.ide.add_custom_task(run_config).unwrap().0;
    let mut tools = AgentTools::new("m");
    let mut s = ToolSession {
        ide: &mut f.ide,
        tools: &mut tools,
    };
    let task = RunTask {
        task_id: id.clone(),
    };
    let plan = s.plan_execution(&task).unwrap();
    assert_eq!(plan.label, "Unit tests");
    assert!(
        plan.details[0].starts_with("custom command: "),
        "{:?}",
        plan.details
    );
    // Run tasks, unknown ids and unapproved calls are refused.
    let err = s.plan_execution(&RunTask { task_id: run_id }).unwrap_err();
    assert_eq!(err.kind, ToolErrorKind::Denied);
    assert_eq!(
        s.plan_execution(&RunTask {
            task_id: "nope".into()
        })
        .unwrap_err()
        .kind,
        ToolErrorKind::Unavailable
    );
    let limits = registry()
        .by_wire_name("axiom__run_task__v1")
        .unwrap()
        .limits;
    let input = ToolInput::RunTask(task.clone());
    assert_eq!(
        s.start_tool(1, &input, &limits, None).unwrap_err().kind,
        ToolErrorKind::Denied
    );
    let changed = ExecutionPlan {
        fingerprint: plan.fingerprint ^ 1,
        ..plan.clone()
    };
    assert_eq!(
        s.start_tool(1, &input, &limits, Some(&changed))
            .unwrap_err()
            .kind,
        ToolErrorKind::Stale
    );
    assert!(s.ide.task_runs().is_empty(), "nothing ran");

    assert_eq!(
        s.start_tool(2, &input, &limits, Some(&plan)).unwrap(),
        ToolStart::Pending
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let output = loop {
        s.ide.poll(Instant::now());
        if let Some(result) = s.poll_tool(2) {
            break result.unwrap();
        }
        assert!(Instant::now() < deadline, "the task did not finish");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(
        output.content.contains("exit code 101"),
        "{}",
        output.content
    );
    assert!(output.content.contains("test add ... FAILED"));

    // Revoking trust makes an approved plan stale.
    s.ide.set_workspace_trust(false).unwrap();
    assert_eq!(
        s.plan_execution(&task).unwrap_err().kind,
        ToolErrorKind::Denied
    );
}

#[test]
fn the_debugger_snapshot_needs_a_paused_session() {
    let mut f = fixture();
    let mut tools = AgentTools::new("m");
    let mut s = ToolSession {
        ide: &mut f.ide,
        tools: &mut tools,
    };
    let err = call(&mut s, 1, "axiom__debugger_snapshot__v1", json!({})).unwrap_err();
    assert!(err.message.contains("not paused"), "{err}");
}

// ---- a whole run -------------------------------------------------------------------

#[derive(Clone, Default)]
struct Model {
    replies: Arc<Mutex<VecDeque<Vec<StreamEvent>>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl Model {
    fn reply(&self, events: Vec<StreamEvent>) {
        self.replies.lock().unwrap().push_back(events);
    }
    fn call(&self, name: &str, args: Value) {
        self.reply(vec![StreamEvent::ToolCall(ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: args,
        })]);
    }
}

impl AiProvider for Model {
    fn describe(&self) -> ProviderDescription {
        ProviderDescription {
            name: "scripted".into(),
            endpoint: "memory".into(),
            model: "m".into(),
        }
    }
    fn stream(
        &self,
        _: &[ChatMessage],
        _: &CancelToken,
        _: &mut dyn FnMut(&str),
    ) -> Result<(), AiError> {
        unreachable!()
    }
    fn stream_events(
        &self,
        request: &ModelRequest,
        _: &CancelToken,
        on_event: &mut dyn FnMut(StreamEvent),
    ) -> Result<(), AiError> {
        self.requests.lock().unwrap().push(request.clone());
        let events = self.replies.lock().unwrap().pop_front();
        for event in events.ok_or_else(|| AiError::Protocol("script ran out".into()))? {
            on_event(event);
        }
        Ok(())
    }
}

fn service(model: &Model) -> AiService {
    let provider = AiProviderId::new("local").unwrap();
    let config = AiConfig {
        enabled: true,
        providers: vec![ProviderConfig {
            id: provider.clone(),
            kind: ProviderKind::OpenAiCompatible,
            endpoint: Endpoint::parse("http://127.0.0.1:9/v1").unwrap(),
            secret: None,
            api_version: None,
            models: vec![ModelConfig {
                id: ModelId::new("m").unwrap(),
                limits: ModelLimits::default(),
                capabilities: ModelCapabilities {
                    tools: true,
                    ..ModelCapabilities::default()
                },
                pricing: None,
            }],
        }],
        routes: BTreeMap::from([(
            Purpose::Agent,
            Route {
                provider,
                model: ModelId::new("m").unwrap(),
            },
        )]),
    };
    let model = model.clone();
    let factory: ClientFactory =
        Arc::new(move |_, _, _| Ok(Arc::new(model.clone()) as Arc<dyn AiProvider>));
    AiService::new(
        AiRegistry::new(config, factory, Arc::new(|_| None)).unwrap(),
        SchedulerLimits::default(),
        Arc::new(|| {}),
    )
}

/// Drive the run until it waits for the user or ends.
fn drive(run: &mut AgentRun, service: &mut AiService, ide: &mut Ide, tools: &mut AgentTools) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        ide.poll(Instant::now());
        for (job, event) in service.poll(&*ide, Instant::now()) {
            run.on_event(job, &event);
        }
        run.tick(service, &mut ToolSession { ide, tools }, Instant::now());
        if run.state().is_terminal() || run.waiting_for_user() {
            return;
        }
        assert!(Instant::now() < deadline, "stuck in {:?}", run.state());
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_agent_run_fixes_code_through_review_and_reports_the_real_test_result() {
    let mut f = fixture();
    f.ide.set_workspace_trust(true).unwrap();
    let task = test_task(
        &mut f.ide,
        &["script", "out:test add ... ok", "out:1 passed", "exit:0"],
    );
    let model = Model::default();
    let mut service = service(&model);
    let mut tools = AgentTools::new("local/m");
    let lib = f.ide.open_file(&f.root.join("src/lib.rs")).unwrap();
    let revision = f.ide.document(lib).unwrap().revision().0;

    model.reply(vec![StreamEvent::Text(
        "1. Read add. 2. Fix it. 3. Run the tests.".into(),
    )]);
    let mut run = AgentRun::start(
        &mut service,
        &f.ide,
        "Fix add",
        AgentLimits::default(),
        true,
        Instant::now(),
    )
    .unwrap();
    drive(&mut run, &mut service, &mut f.ide, &mut tools);
    assert!(matches!(run.state(), AgentState::PlanReady { .. }));

    model.call("axiom__project_info__v1", json!({}));
    model.call(
        "axiom__read_range__v1",
        json!({"path": "src/lib.rs", "start_line": 1, "end_line": 3}),
    );
    model.call(
        "axiom__propose_edit__v1",
        json!({"explanation": "add, not subtract", "changes": [{"path": "src/lib.rs",
            "revision": revision.to_string(), "edits": [{"start_line": 2, "end_line": 2,
            "old_text": "    a - b\n", "new_text": "    a + b\n"}]}]}),
    );
    run.approve_plan(
        &mut service,
        &mut ToolSession {
            ide: &mut f.ide,
            tools: &mut tools,
        },
        Instant::now(),
    )
    .unwrap();
    drive(&mut run, &mut service, &mut f.ide, &mut tools);
    assert!(
        matches!(run.state(), AgentState::ReviewingProposal { .. }),
        "{:?}",
        run.state()
    );
    let requests = model.requests.lock().unwrap().clone();
    let info = match &requests[2].exchanges.last().unwrap() {
        Exchange::ToolResults(r) => r[0].content.clone(),
        other => panic!("{other:?}"),
    };
    assert!(info.contains(&task), "task ids are listed: {info}");
    assert!(
        f.ide.document(lib).unwrap().text.text().contains("a - b"),
        "nothing applied before review"
    );

    // The user applies the reviewed proposal.
    let (call, proposal) = tools.proposal_for_review().unwrap();
    let proposal = proposal.clone();
    f.ide.apply_proposal(&proposal, &|_, _| true).unwrap();
    tools.resolve_proposal(call, Ok(vec!["src/lib.rs".into()]));
    model.call("axiom__run_task__v1", json!({"task_id": task}));
    drive(&mut run, &mut service, &mut f.ide, &mut tools);
    let AgentState::NeedsApproval { plan, .. } = run.state().clone() else {
        panic!("{:?}", run.state());
    };
    assert_eq!(plan.label, "Unit tests");
    assert!(f.ide.task_runs().is_empty(), "not before approval");

    model.reply(vec![StreamEvent::Text("Fixed add; 1 test passed.".into())]);
    run.approve_execution(
        &mut service,
        &mut ToolSession {
            ide: &mut f.ide,
            tools: &mut tools,
        },
        Instant::now(),
    )
    .unwrap();
    drive(&mut run, &mut service, &mut f.ide, &mut tools);
    assert!(
        matches!(run.state(), AgentState::Finished { .. }),
        "{:?}",
        run.state()
    );
    let last = model.requests.lock().unwrap().last().unwrap().clone();
    let Some(Exchange::ToolResults(results)) = last.exchanges.last() else {
        panic!()
    };
    assert!(
        results[0].content.contains("exit code 0"),
        "{}",
        results[0].content
    );
    assert!(results[0].content.contains("1 passed"));
    assert_eq!(
        f.ide.document(lib).unwrap().text.text(),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n"
    );
}
