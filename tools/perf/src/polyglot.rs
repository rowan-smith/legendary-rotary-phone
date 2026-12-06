//! `--polyglot DIR`: advisory measurements against the committed polyglot
//! fixture (`fixtures/polyglot`) with the real language servers, build
//! tools and debug adapters installed on the machine, and a loopback
//! OpenAI-compatible server for AI (so network and inference time are not
//! part of the numbers).
//!
//! Every scenario that needs a missing tool is skipped with a note. No
//! value is a pass/fail threshold.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ide_core::ai::host::ContextRequest;
use ide_core::ai::registry::{AiRegistry, Purpose, default_factory};
use ide_core::ai::service::{AiService, SchedulerLimits};
use ide_core::ai::{AiAction, AiEvent};
use ide_core::config::ConfigPaths;
use ide_core::debug::SessionState;
use ide_core::documents::DocumentId;
use ide_core::languages::lsp::ServiceState;
use ide_core::prediction::PredictionView;
use ide_core::tasks::{RunState, TaskId};
use ide_core::text::{EditCommand, Selection};
use ide_core::{Ide, IdeOptions, ProjectsState, SemanticStatus};
use serde_json::{Value, json};

use super::{memory_json, summarize};

const SETTLE: Duration = Duration::from_secs(15);
const SLOW: Duration = Duration::from_secs(300);

struct Lang {
    name: &'static str,
    file: &'static str,
}

const LANGS: [Lang; 3] = [
    Lang {
        name: "rust",
        file: "rust/calc/src/lib.rs",
    },
    Lang {
        name: "python",
        file: "python/src/shop/pricing.py",
    },
    Lang {
        name: "csharp",
        file: "dotnet/src/Shop.Core/Pricing.cs",
    },
];

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if ["target", "bin", "obj", ".venv", "__pycache__"]
            .iter()
            .any(|n| name == *n)
        {
            continue;
        }
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &to.join(&name))?;
        } else {
            fs::copy(entry.path(), to.join(&name))?;
        }
    }
    Ok(())
}

struct Workspace {
    _dir: tempfile::TempDir,
    root: PathBuf,
    config: PathBuf,
}

fn workspace(fixture: &Path, ai_url: &str) -> Result<Workspace, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let base = ide_core::workspace::canonicalize(dir.path()).map_err(|e| e.to_string())?;
    let root = base.join("polyglot");
    copy_tree(fixture, &root).map_err(|e| format!("{}: {e}", fixture.display()))?;
    let config = base.join("config");
    fs::create_dir_all(config.join("profiles")).map_err(|e| e.to_string())?;
    // A two-second idle grace makes shutdown observable; the rest is the
    // generic profile.
    fs::write(
        config.join("profiles/perf.toml"),
        "id = \"perf\"\nname = \"Perf\"\ntheme = \"builtin.dark\"\n[resources]\nidle_grace_seconds = 2\nmax_running_services = 4\nmax_restarts = 3\n",
    )
    .map_err(|e| e.to_string())?;
    fs::write(
        config.join("settings.toml"),
        format!(
            "profile = \"perf\"\n[ai]\n[[ai.providers]]\nid = \"local\"\nkind = \"local\"\nbase_url = \"{ai_url}\"\nmodels = [\"m\"]\n\n[ai.routes]\nchat = \"local/m\"\n"
        ),
    )
    .map_err(|e| e.to_string())?;
    Ok(Workspace {
        _dir: dir,
        root,
        config,
    })
}

fn open_ide(ws: &Workspace) -> Result<Ide, String> {
    let mut ide = Ide::new(IdeOptions::new(ConfigPaths::at(&ws.config)));
    ide.open_workspace(&ws.root).map_err(|e| e.to_string())?;
    ide.set_workspace_trust(true)?;
    Ok(ide)
}

fn wait(ide: &mut Ide, limit: Duration, mut done: impl FnMut(&Ide) -> bool) -> Option<Duration> {
    let started = Instant::now();
    while started.elapsed() < limit {
        ide.poll(Instant::now());
        if done(ide) {
            return Some(started.elapsed());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

fn running(ide: &Ide, doc: DocumentId) -> bool {
    matches!(
        ide.language_status(doc).semantic,
        SemanticStatus::Service {
            state: ServiceState::Running,
            ..
        }
    )
}

fn single(name: &str, d: Duration) -> Value {
    json!({"name": name, "samples": 1, "median_ms": d.as_secs_f64() * 1000.0})
}

/// A loopback OpenAI-compatible server: answers every request with
/// `chunks` streamed pieces, or holds the stream open when `hold` is set.
fn ai_server(chunks: usize, hold: Arc<AtomicBool>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback");
    let url = format!("http://{}/v1", listener.local_addr().expect("address"));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let hold = Arc::clone(&hold);
            std::thread::spawn(move || {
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
                            break;
                        }
                    }
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => data.extend_from_slice(&buf[..n]),
                    }
                }
                let mut out = String::from(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                );
                for i in 0..chunks {
                    let event = json!({"choices": [{"index": 0, "delta": {"content": format!("word{i} ")}}]});
                    out.push_str(&format!("data: {event}\n\n"));
                }
                if stream.write_all(out.as_bytes()).is_err() {
                    return;
                }
                let _ = stream.flush();
                while hold.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                    if stream.write_all(b": keep-alive\n\n").is_err() {
                        return;
                    }
                }
                let end = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
                let _ = stream.write_all(format!("data: {end}\n\ndata: [DONE]\n\n").as_bytes());
            });
        }
    });
    url
}

fn tool_available(program: &str, args: &[&str]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run_task(ide: &mut Ide, suffix: &str) -> Option<ide_core::tasks::RunId> {
    let id: TaskId = ide
        .task_configs()
        .iter()
        .map(|c| c.id.clone())
        .find(|id| id.0.ends_with(suffix))?;
    let run = ide.run_task(&id).ok()?;
    wait(ide, Duration::from_secs(900), |ide| {
        !ide.task_run(run).is_some_and(|r| r.state.is_active())
    })?;
    matches!(
        ide.task_run(run)?.state,
        RunState::Exited { success: true, .. }
    )
    .then_some(run)
}

fn stopped_after(ide: &Ide, generation: u64) -> bool {
    ide.debug_session().is_some_and(|s| {
        *s.state() == SessionState::Stopped
            && s.suspend_generation() > generation
            && !s.scopes().is_empty()
    })
}

/// Stop at `classify`, then step and predict; returns step latencies and
/// prediction latencies (stop to prediction shown).
fn debug_scenario(
    ide: &mut Ide,
    lib: &Path,
    line: u32,
    open_locals: bool,
    start: impl FnOnce(&mut Ide) -> Result<(), String>,
    steps: usize,
) -> Result<(Vec<Duration>, Vec<Duration>), String> {
    ide.toggle_breakpoint(lib, line)?;
    start(ide)?;
    wait(ide, SLOW, |ide| stopped_after(ide, 0)).ok_or("the breakpoint was not reached")?;
    let mut step_times = Vec::new();
    let mut predict_times = Vec::new();
    let predict = |ide: &mut Ide, since: Instant, out: &mut Vec<Duration>| {
        if open_locals {
            let reference = ide.debug_session().unwrap().scopes()[0].reference;
            let _ = ide.debug_expand(reference);
        }
        if wait(ide, Duration::from_secs(30), |ide| {
            matches!(
                ide.prediction(),
                PredictionView::Ready { .. } | PredictionView::Unavailable(_)
            ) && !matches!(ide.prediction(), PredictionView::Unavailable(w) if w.contains("Open Locals"))
        })
        .is_some()
        {
            out.push(since.elapsed());
        }
    };
    predict(ide, Instant::now(), &mut predict_times);
    for _ in 0..steps {
        let generation = ide.debug_session().unwrap().suspend_generation();
        let started = Instant::now();
        ide.debug_step_over()?;
        if wait(ide, Duration::from_secs(60), |ide| {
            stopped_after(ide, generation)
        })
        .is_none()
        {
            break;
        }
        step_times.push(started.elapsed());
        predict(ide, started, &mut predict_times);
    }
    ide.debug_stop();
    wait(ide, Duration::from_secs(30), |ide| {
        ide.debug_session().is_none_or(|s| !s.state().is_live())
    });
    Ok((step_times, predict_times))
}

pub fn run(
    fixture: &Path,
    n: usize,
    results: &mut Vec<Value>,
    memory: &mut Vec<Value>,
    notes: &mut Vec<String>,
) -> Result<(), String> {
    let hold = Arc::new(AtomicBool::new(false));
    let ai_url = ai_server(200, Arc::clone(&hold));
    memory.push(memory_json("process baseline (before Ide)"));

    // ---- Open and discover: nothing starts ------------------------------
    let ws = workspace(fixture, &ai_url)?;
    let mut samples = Vec::new();
    for _ in 0..n.min(5) {
        let started = Instant::now();
        let mut ide = open_ide(&ws)?;
        ide.request_projects().map_err(|e| format!("{e:?}"))?;
        wait(&mut ide, SLOW, |ide| {
            matches!(ide.projects(), ProjectsState::Ready(_))
        })
        .ok_or("discovery did not finish")?;
        samples.push(started.elapsed());
        ide.shutdown();
    }
    results.push(summarize("polyglot_open_and_discover", &mut samples));
    let mut ide = open_ide(&ws)?;
    ide.request_projects().map_err(|e| format!("{e:?}"))?;
    wait(&mut ide, SLOW, |ide| {
        matches!(ide.projects(), ProjectsState::Ready(_))
    });
    std::thread::sleep(Duration::from_secs(2));
    ide.poll(Instant::now());
    memory.push(memory_json(
        "polyglot open, projects discovered, idle (no server)",
    ));
    assert_eq!(ide.services_spawned(), 0, "nothing starts eagerly");
    ide.shutdown();

    // ---- Each language alone: activation, typing meanwhile, memory,
    // idle shutdown and reactivation -------------------------------------
    for lang in &LANGS {
        let ws = workspace(fixture, &ai_url)?;
        let mut ide = open_ide(&ws)?;
        let path = ws.root.join(lang.file);
        let started = Instant::now();
        let doc = ide.open_file(&path).map_err(|e| e.to_string())?;
        // Keystrokes while the server starts and indexes.
        let mut typing = Vec::new();
        while !running(&ide, doc) && started.elapsed() < SLOW {
            let t = Instant::now();
            ide.edit(doc, EditCommand::Insert("x".into()));
            typing.push(t.elapsed());
            ide.edit(doc, EditCommand::Backspace);
            ide.poll(Instant::now());
            std::thread::sleep(Duration::from_millis(16));
        }
        if !running(&ide, doc) {
            notes.push(format!(
                "{}: the language server did not start (is it installed?)",
                lang.name
            ));
            ide.shutdown();
            continue;
        }
        results.push(single(
            &format!("activation_{}_open_to_running", lang.name),
            started.elapsed(),
        ));
        results.push(summarize(
            &format!("keystroke_during_{}_activation", lang.name),
            &mut typing,
        ));
        std::thread::sleep(SETTLE);
        ide.poll(Instant::now());
        memory.push(memory_json(&format!(
            "{}: one file open, server settled {} s",
            lang.name,
            SETTLE.as_secs()
        )));
        let spawned = ide.services_spawned();
        ide.close_document(doc, true).map_err(|e| e.to_string())?;
        if let Some(d) = wait(&mut ide, Duration::from_secs(30), |ide| {
            ide.service_pids().is_empty()
        }) {
            results.push(single(
                &format!("idle_shutdown_{}_incl_2s_grace", lang.name),
                d,
            ));
        }
        memory.push(memory_json(&format!("{}: after idle shutdown", lang.name)));
        let started = Instant::now();
        let doc = ide.open_file(&path).map_err(|e| e.to_string())?;
        if wait(&mut ide, SLOW, |ide| running(ide, doc)).is_some() {
            results.push(single(
                &format!("reactivation_{}_open_to_running", lang.name),
                started.elapsed(),
            ));
        }
        assert_eq!(ide.services_spawned(), spawned + 1);
        ide.shutdown();
    }

    // ---- All three at once ---------------------------------------------
    let ws = workspace(fixture, &ai_url)?;
    let mut ide = open_ide(&ws)?;
    let mut docs = Vec::new();
    for lang in &LANGS {
        let doc = ide
            .open_file(&ws.root.join(lang.file))
            .map_err(|e| e.to_string())?;
        docs.push(doc);
    }
    wait(&mut ide, SLOW, |ide| docs.iter().all(|d| running(ide, *d)));
    std::thread::sleep(SETTLE);
    ide.poll(Instant::now());
    memory.push(memory_json(
        "mixed: one file per language open, servers settled",
    ));

    // ---- AI: context, streaming, cancel, input meanwhile ----------------
    let settings = ide.settings().ai.clone().ok_or("no [ai] settings")?;
    let config = settings.to_config().map_err(|e| e.to_string())?;
    let registry = AiRegistry::new(config, default_factory(), Arc::new(|_| None))
        .map_err(|e| e.to_string())?;
    let mut service = AiService::new(registry, SchedulerLimits::default(), Arc::new(|| {}));
    memory.push(memory_json("mixed + AI service created (idle)"));
    let doc = docs[0];
    ide.set_selection(doc, Selection::caret(0));
    ide.select_all(doc);
    let request = ContextRequest::Selection {
        document: doc.as_u64(),
    };
    let mut prepare = Vec::new();
    let mut first_chunk = Vec::new();
    let mut total = Vec::new();
    let mut typing = Vec::new();
    for _ in 0..n {
        let started = Instant::now();
        let prepared = service
            .prepare(&ide, Purpose::Chat, AiAction::ExplainSelection, &request)
            .map_err(|e| e.to_string())?;
        prepare.push(started.elapsed());
        let sent = Instant::now();
        let job = service
            .send(&ide, prepared, Instant::now())
            .map_err(|e| e.to_string())?;
        let mut first = None;
        'job: loop {
            // Typing into another document while the answer streams.
            let t = Instant::now();
            ide.edit(docs[1], EditCommand::Insert("y".into()));
            typing.push(t.elapsed());
            ide.edit(docs[1], EditCommand::Backspace);
            ide.poll(Instant::now());
            for (id, event) in service.poll(&ide, Instant::now()) {
                if id != job {
                    continue;
                }
                if matches!(event, AiEvent::Chunk(_)) && first.is_none() {
                    first = Some(sent.elapsed());
                }
                if event.is_terminal() {
                    break 'job;
                }
            }
            if sent.elapsed() > Duration::from_secs(30) {
                return Err("the loopback AI request did not finish".into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        total.push(sent.elapsed());
        first_chunk.extend(first);
    }
    results.push(summarize("ai_prepare_context_selection", &mut prepare));
    results.push(summarize(
        "ai_loopback_send_to_first_chunk",
        &mut first_chunk,
    ));
    results.push(summarize("ai_loopback_200_chunks_send_to_done", &mut total));
    results.push(summarize("keystroke_while_ai_streams", &mut typing));
    hold.store(true, Ordering::SeqCst);
    let mut cancel = Vec::new();
    for _ in 0..n.min(10) {
        let prepared = service
            .prepare(&ide, Purpose::Chat, AiAction::ExplainSelection, &request)
            .map_err(|e| e.to_string())?;
        let job = service
            .send(&ide, prepared, Instant::now())
            .map_err(|e| e.to_string())?;
        wait(&mut ide, Duration::from_millis(200), |_| false);
        let started = Instant::now();
        service.cancel(job);
        loop {
            if service
                .poll(&ide, Instant::now())
                .iter()
                .any(|(id, e)| *id == job && e.is_terminal())
            {
                break;
            }
            if started.elapsed() > Duration::from_secs(10) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        cancel.push(started.elapsed());
    }
    hold.store(false, Ordering::SeqCst);
    results.push(summarize("ai_cancel_to_terminal_event", &mut cancel));
    let wait_idle = Instant::now();
    while service.active_jobs() > 0 && wait_idle.elapsed() < Duration::from_secs(10) {
        service.poll(&ide, Instant::now());
        std::thread::sleep(Duration::from_millis(5));
    }
    memory.push(memory_json("mixed + AI after requests (idle)"));
    ide.shutdown();
    notes.push(
        "AI numbers use a loopback server that answers at once: they are Sorite's own overhead, without network or inference time".into(),
    );

    // ---- Debugger: step and prediction latency with real adapters -------
    let ws = workspace(fixture, &ai_url)?;
    let lldb = ["lldb-dap", "lldb-dap-18", "lldb-dap-19", "lldb-dap-20"]
        .iter()
        .any(|p| tool_available(p, &["--help"]));
    if lldb && tool_available("cargo", &["--version"]) {
        let mut ide = open_ide(&ws)?;
        ide.request_projects().map_err(|e| format!("{e:?}"))?;
        wait(&mut ide, SLOW, |ide| {
            matches!(ide.projects(), ProjectsState::Ready(_))
        });
        match run_task(&mut ide, "axiom.rust/project#rust#build") {
            Some(build) => {
                let lib = ws.root.join("rust/calc/src/lib.rs");
                match debug_scenario(
                    &mut ide,
                    &lib,
                    8,
                    false,
                    |ide| ide.debug_artifact(build, "app").map(|_| ()),
                    6,
                ) {
                    Ok((mut steps, mut predictions)) => {
                        results.push(summarize("debug_step_over_lldb_dap", &mut steps));
                        results.push(summarize(
                            "prediction_stop_to_shown_lldb_dap",
                            &mut predictions,
                        ));
                    }
                    Err(err) => notes.push(format!("rust debugger scenario failed: {err}")),
                }
            }
            None => notes.push("rust: the build failed; debugger scenario skipped".into()),
        }
        ide.shutdown();
    } else {
        notes.push("lldb-dap or cargo is missing: Rust debugger scenario skipped".into());
    }
    if tool_available("python3", &["-c", "import debugpy"]) {
        let mut ide = open_ide(&ws)?;
        ide.request_projects().map_err(|e| format!("{e:?}"))?;
        wait(&mut ide, SLOW, |ide| {
            matches!(ide.projects(), ProjectsState::Ready(_))
        });
        let project = match ide.projects() {
            ProjectsState::Ready(r) => r
                .projects
                .iter()
                .find(|p| p.language.as_str() == "python")
                .map(|p| p.id.clone()),
            _ => None,
        }
        .ok_or("no Python project")?;
        let main = ws.root.join("python/src/shop/__main__.py");
        let lib = ws.root.join("python/src/shop/pricing.py");
        match debug_scenario(
            &mut ide,
            &lib,
            7,
            true,
            |ide| ide.debug_program(&project, &main).map(|_| ()),
            6,
        ) {
            Ok((mut steps, mut predictions)) => {
                results.push(summarize("debug_step_over_debugpy", &mut steps));
                results.push(summarize(
                    "prediction_stop_to_shown_debugpy",
                    &mut predictions,
                ));
            }
            Err(err) => notes.push(format!("python debugger scenario failed: {err}")),
        }
        ide.shutdown();
    } else {
        notes.push("debugpy is missing: Python debugger scenario skipped".into());
    }
    if !tool_available("netcoredbg", &["--version"]) {
        notes.push("netcoredbg is missing: C# debugger scenario not measured".into());
    }
    Ok(())
}
