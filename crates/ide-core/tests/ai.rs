//! The editor core as AI host: real `Ide` state behind the `AiHost`
//! boundary, driven through `AiService` with an in-memory provider (the
//! HTTP transport has its own tests in `ide-ai`).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ide_core::ai::context::ContextBudget;
use ide_core::ai::edit::parse_edit_plan;
use ide_core::ai::host::{AiHost, ContextRequest, HostError};
use ide_core::ai::registry::{
    AiConfig, AiProviderId, AiRegistry, ClientFactory, ModelConfig, ModelId, ModelLimits,
    ProviderConfig, ProviderKind, Purpose, Route,
};
use ide_core::ai::service::{AiJobId, AiService, Answer, Instruction, SchedulerLimits};
use ide_core::ai::{
    AiAction, AiError, AiEvent, AiProvider, CancelToken, ChatMessage, Endpoint, ProviderDescription,
};
use ide_core::config::ConfigPaths;
use ide_core::text::{EditCommand, Selection};
use ide_core::{Ide, IdeOptions};

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    other: PathBuf,
    config: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {\n    helper();\n}\n").unwrap();
    let other = dir.path().join("other");
    fs::create_dir_all(&other).unwrap();
    let config = dir.path().join("config");
    Fixture {
        root,
        other,
        config,
        _dir: dir,
    }
}

fn ide(f: &Fixture) -> Ide {
    let mut ide = Ide::new(IdeOptions::new(ConfigPaths::at(&f.config)));
    ide.open_workspace(&f.root).unwrap();
    ide
}

/// A provider that streams one chunk and then holds the request open until
/// it is cancelled, recording that the cancellation reached it.
struct Holding {
    started: Arc<AtomicUsize>,
    saw_cancel: Arc<AtomicBool>,
}

impl AiProvider for Holding {
    fn describe(&self) -> ProviderDescription {
        ProviderDescription {
            name: "holding".into(),
            endpoint: "memory".into(),
            model: "m".into(),
        }
    }
    fn stream(
        &self,
        messages: &[ChatMessage],
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&str),
    ) -> Result<(), AiError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        assert!(
            messages.iter().any(|m| m.content.contains("helper();")),
            "the shared selection reaches the provider"
        );
        on_chunk("Working");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cancel.is_cancelled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if cancel.is_cancelled() {
            self.saw_cancel.store(true, Ordering::SeqCst);
            return Err(AiError::Cancelled);
        }
        Ok(())
    }
}

struct Setup {
    service: AiService,
    started: Arc<AtomicUsize>,
    saw_cancel: Arc<AtomicBool>,
}

fn setup() -> Setup {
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
                capabilities: ide_core::ai::ModelCapabilities::default(),
                pricing: None,
            }],
        }],
        routes: BTreeMap::from([
            (
                Purpose::Chat,
                Route {
                    provider: provider.clone(),
                    model: ModelId::new("m").unwrap(),
                },
            ),
            (
                Purpose::Edit,
                Route {
                    provider,
                    model: ModelId::new("m").unwrap(),
                },
            ),
        ]),
    };
    let started = Arc::new(AtomicUsize::new(0));
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let (s, c) = (Arc::clone(&started), Arc::clone(&saw_cancel));
    let factory: ClientFactory = Arc::new(move |_, _, _| {
        Ok(Arc::new(Holding {
            started: Arc::clone(&s),
            saw_cancel: Arc::clone(&c),
        }) as Arc<dyn AiProvider>)
    });
    let registry = AiRegistry::new(config, factory, Arc::new(|_| None)).unwrap();
    Setup {
        service: AiService::new(registry, SchedulerLimits::default(), Arc::new(|| {})),
        started,
        saw_cancel,
    }
}

fn wait(mut done: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Start an explain-selection job on the whole of `src/main.rs`.
fn start_job(ide: &mut Ide, f: &Fixture, s: &mut Setup) -> AiJobId {
    let doc = ide.open_file(&f.root.join("src/main.rs")).unwrap();
    ide.select_all(doc);
    let prepared = s
        .service
        .prepare(
            ide,
            Purpose::Chat,
            AiAction::ExplainSelection,
            &ContextRequest::Selection {
                document: doc.as_u64(),
            },
        )
        .unwrap();
    let job = s.service.send(ide, prepared, Instant::now()).unwrap();
    wait(
        || s.started.load(Ordering::SeqCst) == 1,
        "the provider call",
    );
    job
}

/// Poll until `job` reports a terminal event and return it.
fn terminal(s: &mut Setup, ide: &Ide, job: AiJobId) -> AiEvent {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        for (id, event) in s.service.poll(ide, Instant::now()) {
            if id == job && event.is_terminal() {
                return event;
            }
        }
        assert!(Instant::now() < deadline, "no terminal event");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn host_answers_from_core_state_and_respects_sharing() {
    let f = fixture();
    let mut ide = ide(&f);
    let doc = ide.open_file(&f.root.join("src/main.rs")).unwrap();

    let scope = ide.ai_scope().expect("a workspace is open");
    assert_eq!(scope.epoch, ide.permission_epoch());
    assert!(ide.sharing_allowed().is_ok());

    let request = ContextRequest::Selection {
        document: doc.as_u64(),
    };
    assert!(
        matches!(ide.ai_context(&request), Err(HostError::Unavailable(_))),
        "nothing is selected yet"
    );
    ide.set_selection(
        doc,
        Selection {
            anchor: 16,
            head: 24,
        },
    );
    let item = ide.ai_context(&request).unwrap();
    assert_eq!(item.text, "helper()");
    assert_eq!(item.file_name.as_deref(), Some("main.rs"));
    assert_eq!(item.language, "Rust");

    // A closed or unknown document is not readable through the host.
    assert!(matches!(
        ide.ai_context(&ContextRequest::Selection { document: u64::MAX }),
        Err(HostError::Unavailable(_))
    ));

    // Denying sharing changes the epoch and closes the boundary.
    ide.set_workspace_sharing(false).unwrap();
    assert_ne!(ide.ai_scope().unwrap().epoch, scope.epoch);
    assert!(matches!(ide.sharing_allowed(), Err(HostError::Denied(_))));
    assert!(matches!(
        ide.ai_context(&request),
        Err(HostError::Denied(_))
    ));
}

#[test]
fn without_a_workspace_nothing_is_shared() {
    let f = fixture();
    let ide = Ide::new(IdeOptions::new(ConfigPaths::at(&f.config)));
    assert!(ide.ai_scope().is_none());
    assert_eq!(ide.sharing_allowed(), Err(HostError::NoWorkspace));
    let s = setup();
    let err = s
        .service
        .prepare(
            &ide,
            Purpose::Chat,
            AiAction::ExplainSelection,
            &ContextRequest::Selection { document: 0 },
        )
        .unwrap_err();
    assert!(matches!(err, AiError::Denied(_)), "{err:?}");
}

#[test]
fn revoking_sharing_cancels_a_running_request() {
    let f = fixture();
    let mut ide = ide(&f);
    let mut s = setup();
    let job = start_job(&mut ide, &f, &mut s);
    assert_eq!(s.service.active_jobs(), 1);

    ide.set_workspace_sharing(false).unwrap();
    assert_eq!(terminal(&mut s, &ide, job), AiEvent::Cancelled);
    assert_eq!(s.service.active_jobs(), 0);
    wait(
        || s.saw_cancel.load(Ordering::SeqCst),
        "the provider to observe cancellation",
    );
    let outcome = s.service.audit().last().unwrap().outcome.clone();
    assert!(outcome.contains("permission"), "{outcome}");
}

#[test]
fn changing_workspace_cancels_running_and_invalidates_prepared_requests() {
    let f = fixture();
    let mut ide = ide(&f);
    let mut s = setup();
    let job = start_job(&mut ide, &f, &mut s);

    // A second request was previewed but not yet sent.
    let doc = ide.open_file(&f.root.join("src/main.rs")).unwrap();
    let prepared = s
        .service
        .prepare(
            &ide,
            Purpose::Chat,
            AiAction::ExplainSelection,
            &ContextRequest::Selection {
                document: doc.as_u64(),
            },
        )
        .unwrap();

    ide.close_document(doc, true).unwrap();
    ide.open_workspace(&f.other).unwrap();
    assert_eq!(terminal(&mut s, &ide, job), AiEvent::Cancelled);
    wait(
        || s.saw_cancel.load(Ordering::SeqCst),
        "the provider to observe cancellation",
    );

    let err = s.service.send(&ide, prepared, Instant::now()).unwrap_err();
    assert!(matches!(err, AiError::Stale(_)), "{err:?}");
    assert_eq!(s.started.load(Ordering::SeqCst), 1, "nothing else was sent");
}

#[test]
fn turning_ai_off_cancels_and_blocks_new_requests() {
    let f = fixture();
    let mut ide = ide(&f);
    let mut s = setup();
    let job = start_job(&mut ide, &f, &mut s);

    s.service.set_enabled(false);
    assert_eq!(terminal(&mut s, &ide, job), AiEvent::Cancelled);
    let doc = ide.open_file(&f.root.join("src/main.rs")).unwrap();
    let err = s
        .service
        .prepare(
            &ide,
            Purpose::Chat,
            AiAction::ExplainSelection,
            &ContextRequest::Selection {
                document: doc.as_u64(),
            },
        )
        .unwrap_err();
    assert_eq!(err, AiError::Disabled);
}

#[test]
fn editing_continues_while_a_request_is_running() {
    let f = fixture();
    let mut ide = ide(&f);
    let mut s = setup();
    let job = start_job(&mut ide, &f, &mut s);
    let doc = ide.open_file(&f.root.join("src/main.rs")).unwrap();
    let before = ide.document(doc).unwrap().revision();

    // The provider is holding its request open on its own thread; the
    // core keeps accepting edits and the service keeps polling.
    ide.set_selection(doc, Selection::caret(0));
    for ch in "// note\n".chars() {
        ide.edit(doc, EditCommand::Type(ch.to_string()));
        let _ = s.service.poll(&ide, Instant::now());
    }
    assert_eq!(s.service.active_jobs(), 1, "the request is still running");
    assert!(ide.document(doc).unwrap().revision() > before);
    assert!(
        ide.document(doc)
            .unwrap()
            .text
            .text()
            .starts_with("// note\nfn main()")
    );

    s.service.cancel(job);
    assert_eq!(terminal(&mut s, &ide, job), AiEvent::Cancelled);
}

#[test]
fn attached_files_stay_inside_the_workspace_and_secret_files_are_refused() {
    let f = fixture();
    fs::write(f.root.join("src/lib.rs"), "pub fn lib() {}\n").unwrap();
    fs::write(f.root.join(".env"), "API_KEY=abcdefghijklmnop\n").unwrap();
    fs::create_dir_all(f.root.join("target/debug")).unwrap();
    fs::write(f.root.join("target/debug/out.txt"), "build output").unwrap();
    fs::write(f.other.join("private.rs"), "outside").unwrap();
    fs::write(f.root.join("big.txt"), "x".repeat(300 * 1024)).unwrap();
    let ide = ide(&f);
    let file = |path: PathBuf| ContextRequest::File { path };

    let item = ide.ai_context(&file(f.root.join("src/lib.rs"))).unwrap();
    assert_eq!(item.text, "pub fn lib() {}\n");
    // Under the workspace root as the core holds it (canonical: on macOS
    // /var is /private/var; on Windows the drive form is normalised).
    let shared = item.path.unwrap();
    assert!(
        shared.starts_with(ide.workspace().unwrap().root()),
        "{shared:?}"
    );
    assert!(shared.ends_with("src/lib.rs"));
    assert_eq!(item.language, "rust");

    let refused = |path: PathBuf| match ide.ai_context(&file(path)) {
        Err(HostError::Unavailable(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(refused(f.root.join(".env")).contains("secrets"));
    assert!(refused(f.root.join("target/debug/out.txt")).contains("build"));
    assert!(refused(f.other.join("private.rs")).contains("outside"));
    assert!(refused(f.root.join("src/../../other/private.rs")).contains("outside"));
    assert!(refused(f.root.join("big.txt")).contains("larger than"));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(f.other.join("private.rs"), f.root.join("src/link.rs")).unwrap();
        assert!(refused(f.root.join("src/link.rs")).contains("link"));
        // Links are never followed, so a harmless name cannot alias a
        // secret file (previously refused by the name it resolved to).
        std::os::unix::fs::symlink(f.root.join(".env"), f.root.join("src/config.txt")).unwrap();
        assert!(refused(f.root.join("src/config.txt")).contains("link"));
        // A linked parent folder is not followed either, even when it
        // stays inside the workspace.
        std::os::unix::fs::symlink(f.root.join("src"), f.root.join("alias")).unwrap();
        assert!(refused(f.root.join("alias/lib.rs")).contains("link"));
        std::os::unix::fs::symlink(&f.other, f.root.join("out")).unwrap();
        assert!(refused(f.root.join("out/private.rs")).contains("link"));
    }
}

#[test]
fn symbols_windows_and_other_sources_come_from_core_state() {
    let f = fixture();
    let mut ide = ide(&f);
    let doc = ide.open_file(&f.root.join("src/main.rs")).unwrap();

    let symbol = ide
        .ai_context(&ContextRequest::SymbolAt {
            document: doc.as_u64(),
            line: 2,
        })
        .unwrap();
    assert_eq!(symbol.lines, Some((1, 3)));
    assert_eq!(symbol.text, "fn main() {\n    helper();\n}\n");

    // Top-level code (a script) has no enclosing definition: the lines
    // around it are shared instead of nothing.
    fs::write(
        f.root.join("script.py"),
        "import os\n\nvalue = os.sep\nprint(value)\n",
    )
    .unwrap();
    let script = ide.open_file(&f.root.join("script.py")).unwrap();
    let around = ide
        .ai_context(&ContextRequest::SymbolAt {
            document: script.as_u64(),
            line: 3,
        })
        .unwrap();
    assert_eq!(around.lines, Some((1, 4)));
    assert_eq!(around.text, "import os\n\nvalue = os.sep\nprint(value)\n");

    // A document too large to parse on the caller's thread shares the
    // lines around the caret instead of a definition.
    let body: String = (0..20_000)
        .map(|i| format!("fn f{i}() {{ let x = {i}; }}\n"))
        .collect();
    assert!(body.len() > 256 * 1024);
    fs::write(f.root.join("src/big.rs"), &body).unwrap();
    let big = ide.open_file(&f.root.join("src/big.rs")).unwrap();
    let window = ide
        .ai_context(&ContextRequest::SymbolAt {
            document: big.as_u64(),
            line: 15_000,
        })
        .unwrap();
    assert_eq!(window.lines, Some((14_990, 15_010)));
    assert!(window.text.starts_with("fn f14989() {"));
    assert_eq!(window.text.lines().count(), 21);

    let window = ide
        .ai_context(&ContextRequest::Document {
            document: doc.as_u64(),
            around_line: Some(2),
        })
        .unwrap();
    assert_eq!(window.lines, Some((1, 4)));

    for (request, why) in [
        (
            ContextRequest::Diagnostics { document: None },
            "no problems",
        ),
        (ContextRequest::SearchResults, "Find in Files"),
        (ContextRequest::DebugSnapshot, "not paused"),
        (ContextRequest::GitChanges, "version-control"),
    ] {
        assert!(
            matches!(ide.ai_context(&request), Err(HostError::Unavailable(m)) if m.contains(why)),
            "{request:?}"
        );
    }

    // Find in Files results are shared as workspace-relative lines.
    ide.search_workspace(
        &ide_core::search::SearchQuery::literal("helper"),
        ide_core::search::SearchLimits::default(),
    )
    .unwrap();
    wait(
        || {
            ide.poll(Instant::now());
            matches!(ide.search_state(), ide_core::search::SearchState::Done(_))
        },
        "the search",
    );
    let results = ide.ai_context(&ContextRequest::SearchResults).unwrap();
    assert_eq!(results.text, "src/main.rs:2: helper();\n");
}

#[test]
fn an_edit_after_the_preview_stops_the_send() {
    let f = fixture();
    let mut ide = ide(&f);
    let mut s = setup();
    let doc = ide.open_file(&f.root.join("src/main.rs")).unwrap();
    ide.select_all(doc);
    let prepared = s
        .service
        .prepare(
            &ide,
            Purpose::Chat,
            AiAction::ExplainSelection,
            &ContextRequest::Selection {
                document: doc.as_u64(),
            },
        )
        .unwrap();
    assert!(prepared.preview().contains("helper();"));
    ide.edit(doc, EditCommand::Type("x".into()));
    ide.select_all(doc);
    let err = s.service.send(&ide, prepared, Instant::now()).unwrap_err();
    assert!(matches!(err, AiError::Stale(_)), "{err:?}");
    assert_eq!(s.started.load(Ordering::SeqCst), 0, "nothing was sent");
}

/// An edit plan as a model would answer, for `src/main.rs` at `revision`.
fn plan_json(path: &str, revision: u64, old: &str, new: &str) -> String {
    serde_json::json!({
        "explanation": "rename the call",
        "evidence": ["helper is undefined"],
        "conflicts": ["tests were not run"],
        "changes": [{
            "path": path,
            "revision": revision.to_string(),
            "edits": [{"start_line": 2, "end_line": 2, "old_text": old, "new_text": new}]
        }],
        "new_files": [{"path": "src/new_test.rs", "text": "#[test]\nfn t() {}\n"}]
    })
    .to_string()
}

#[test]
fn edit_plans_become_reviewable_proposals_only_for_shared_current_files() {
    let f = fixture();
    let mut ide = ide(&f);
    let s = setup();
    fs::write(f.root.join(".env"), "TOKEN=abc\n").unwrap();
    fs::write(f.root.join("src/lib.rs"), "pub fn a() {}\npub fn b() {}\n").unwrap();
    let doc = ide.open_file(&f.root.join("src/main.rs")).unwrap();
    let prepared = s
        .service
        .prepare_with(
            &ide,
            Purpose::Edit,
            Instruction::Edit("call fixed() instead".into()),
            &[
                ContextRequest::Document {
                    document: doc.as_u64(),
                    around_line: None,
                },
                ContextRequest::File {
                    path: "src/lib.rs".into(),
                },
            ],
            &[],
            ContextBudget::default(),
        )
        .unwrap();
    assert_eq!(prepared.answer, Answer::EditPlan);
    // The strict format and the revisions are what the model is shown.
    let system = prepared.request.system.clone().unwrap();
    assert!(system.contains("exactly one JSON object"));
    let revision = ide.document(doc).unwrap().revision().0;
    assert!(
        prepared
            .body
            .contains(&format!("revision=\\\"{revision}\\\""))
    );
    let shared = prepared.shared_files();
    assert_eq!(shared.len(), 2);

    let refused = |ide: &Ide, json: String| {
        let plan = parse_edit_plan(&json).unwrap();
        ide.proposal_from_plan("AI", "m", &plan, &shared)
            .unwrap_err()
            .join("; ")
    };
    // Wrong revision echoed, files never shared, secrets and build output.
    assert!(
        refused(
            &ide,
            plan_json("src/main.rs", revision + 7, "    helper();\n", "x\n")
        )
        .contains("revision")
    );
    fs::write(f.root.join("src/other.rs"), "a\nb\n").unwrap();
    assert!(refused(&ide, plan_json("src/other.rs", 1, "b\n", "x\n")).contains("not shared"));
    assert!(refused(&ide, plan_json(".env", 1, "x\n", "y\n")).contains("refused"));
    let new_in_target = plan_json("src/main.rs", revision, "    helper();\n", "x\n")
        .replace("src/new_test.rs", "target/debug/evil.rs");
    assert!(refused(&ide, new_in_target).contains("refused"));
    let existing = plan_json("src/main.rs", revision, "    helper();\n", "x\n")
        .replace("src/new_test.rs", "src/other.rs");
    assert!(refused(&ide, existing).contains("already exists"));
    let no_folder = plan_json("src/main.rs", revision, "    helper();\n", "x\n")
        .replace("src/new_test.rs", "tests/new_test.rs");
    assert!(refused(&ide, no_folder).contains("does not exist"));

    // Old text that does not match is caught by the common preflight.
    let mismatch =
        parse_edit_plan(&plan_json("src/main.rs", revision, "    other();\n", "x\n")).unwrap();
    let proposal = ide
        .proposal_from_plan("AI", "m", &mismatch, &shared)
        .unwrap();
    assert!(ide.preflight(&proposal).is_err());

    // A valid plan, applied and undone through the common flow:: open document by revision, file by content, a new file.
    let good = parse_edit_plan(&plan_json(
        "src/main.rs",
        revision,
        "    helper();\n",
        "    fixed();\n",
    ))
    .unwrap();
    let proposal = ide
        .proposal_from_plan("AI: edit", "local/m", &good, &shared)
        .unwrap();
    assert_eq!(proposal.changes.len(), 2);
    assert!(
        proposal
            .evidence
            .iter()
            .any(|e| e.contains("tests were not run"))
    );
    ide.preflight(&proposal).unwrap();
    let preview = ide.preview_proposal(&proposal).unwrap();
    assert!(preview.iter().any(|p| p.is_new));
    let tx = ide.apply_proposal(&proposal, &|_, _| true).unwrap();
    assert_eq!(
        ide.document(doc).unwrap().text.text(),
        "fn main() {\n    fixed();\n}\n"
    );
    assert!(ide.document(doc).unwrap().is_dirty(), "applied, not saved");
    ide.undo_transaction(tx).unwrap();
    assert_eq!(
        ide.document(doc).unwrap().text.text(),
        "fn main() {\n    helper();\n}\n"
    );
    assert!(
        !f.root.join("src/new_test.rs").exists(),
        "nothing was written to disk"
    );

    // An edit after sharing makes the plan stale.
    ide.edit(doc, EditCommand::Type("// ".into()));
    assert!(
        refused(
            &ide,
            plan_json("src/main.rs", revision, "    helper();\n", "x\n")
        )
        .contains("changed")
    );
    // So does a change on disk to a shared file that is not open.
    let lib_revision = shared
        .iter()
        .find(|(p, _)| p.ends_with("src/lib.rs"))
        .map(|(_, r)| *r)
        .unwrap();
    fs::write(f.root.join("src/lib.rs"), "changed\n").unwrap();
    let lib = serde_json::json!({
        "explanation": "x",
        "changes": [{"path": "src/lib.rs", "revision": lib_revision.to_string(),
            "edits": [{"start_line": 1, "end_line": 1, "old_text": "pub fn a() {}\n", "new_text": ""}]}]
    })
    .to_string();
    let why = refused(&ide, lib);
    assert!(why.contains("changed on disk"), "{why}");
}

#[cfg(unix)]
#[test]
fn edit_plans_cannot_reach_outside_through_links() {
    let f = fixture();
    let ide = ide(&f);
    std::os::unix::fs::symlink(&f.other, f.root.join("linked")).unwrap();
    fs::write(f.other.join("private.rs"), "secret\n").unwrap();
    let plan = parse_edit_plan(
        &serde_json::json!({
            "explanation": "x",
            "changes": [{"path": "linked/private.rs", "revision": "1",
                "edits": [{"start_line": 1, "end_line": 1, "old_text": "secret\n", "new_text": ""}]}],
            "new_files": [{"path": "linked/new.rs", "text": "x"}]
        })
        .to_string(),
    )
    .unwrap();
    let shared = vec![(f.other.join("private.rs"), 1)];
    let problems = ide
        .proposal_from_plan("AI", "m", &plan, &shared)
        .unwrap_err();
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(
        problems.iter().all(|p| p.contains("outside")),
        "{problems:?}"
    );
}

#[test]
fn commands_explain_missing_capabilities_and_the_caret_window_is_marked() {
    let f = fixture();
    let mut ide = ide(&f);
    let s = setup();
    let doc = ide.open_file(&f.root.join("src/main.rs")).unwrap();
    // Review Changes needs version control, which this version lacks.
    let review = ide_core::ai::commands::AiCommand::ReviewChanges;
    let requests = review
        .context(&ide_core::ai::commands::CommandSite::default())
        .unwrap();
    let err = s
        .service
        .prepare_with(
            &ide,
            review.purpose(),
            Instruction::Command(review),
            &requests,
            &[],
            ContextBudget::default(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("version-control"), "{err}");

    // The inline window carries the caret marker at the caret.
    ide.go_to_line(doc, 2, Some(5));
    let offset = ide.document(doc).unwrap().selection.head;
    let item = ide
        .ai_context(&ContextRequest::Caret {
            document: doc.as_u64(),
            offset,
        })
        .unwrap();
    assert_eq!(item.text, "fn main() {\n    <|cursor|>helper();\n}\n");
    assert!(matches!(
        ide.ai_context(&ContextRequest::Caret {
            document: doc.as_u64(),
            offset: 10_000,
        }),
        Err(HostError::Unavailable(_))
    ));
}
