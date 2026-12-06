//! Outbound AI privacy against a loopback HTTP fixture that captures the
//! exact request bytes: the real `Ide` host, the production client factory
//! and synthetic secrets. No hosted service is contacted and no key is used.
//!
//! Covers: selection and attached-file redaction (what arrives is the
//! previewed body, byte for byte), built-in and user `[ai] exclude` rules
//! (case-insensitive), a nested folder with sharing turned off, approval
//! binding (a preview changed after it was built is refused before any
//! connection), and disabled AI / revoked sharing / provider change sending
//! nothing.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use ide_core::ai::context::ContextBudget;
use ide_core::ai::host::ContextRequest;
use ide_core::ai::registry::{AiRegistry, Purpose, default_factory};
use ide_core::ai::service::{AiService, Instruction, Prepared, SchedulerLimits};
use ide_core::ai::{AiError, AiEvent};
use ide_core::config::ConfigPaths;
use ide_core::{Ide, IdeOptions};

/// Synthetic secrets: never real keys, but in formats the redactor knows.
const ASSIGNED: &str = "SYNTHETIC-assigned-value-7f3a";
const PEM_LINE: &str = "MIISYNTHETICPEMBODYLINE0123456789";

struct Received {
    head: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Received {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if data.len() >= end + 4 + length {
                return Received {
                    body: data[end + 4..end + 4 + length].to_vec(),
                    head,
                };
            }
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => {
                return Received {
                    head: String::from_utf8_lossy(&data).to_ascii_lowercase(),
                    body: Vec::new(),
                };
            }
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    }
}

/// Answers every connection with a one-chunk OpenAI-compatible stream and
/// reports each request received.
fn serve() -> (String, mpsc::Receiver<Received>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let request = read_request(&mut stream);
            if tx.send(request).is_err() {
                return;
            }
            let response = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                 data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n\
                 data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                 data: [DONE]\n\n";
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let mut rest = [0u8; 1024];
            while matches!(stream.read(&mut rest), Ok(n) if n > 0) {}
        }
    });
    (url, rx)
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    ide: Ide,
    service: AiService,
    requests: mpsc::Receiver<Received>,
}

/// `exclude` goes to `[ai] exclude`; `src/restricted` has sharing turned
/// off by its own decision before the parent is opened.
fn fixture(exclude: &[&str]) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = ide_core::workspace::canonicalize(dir.path()).unwrap();
    let root = base.join("project");
    fs::create_dir_all(root.join("src/private")).unwrap();
    fs::create_dir_all(root.join("src/restricted")).unwrap();
    fs::create_dir_all(root.join("Target/debug")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        format!(
            "fn main() {{\n    let api_key = \"{ASSIGNED}\";\n    helper();\n}}\n\
             const KEY: &str = \"\n-----BEGIN PRIVATE KEY-----\n{PEM_LINE}\n-----END PRIVATE KEY-----\n\";\n"
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        format!("pub const PASSWORD: &str = \"{ASSIGNED}\";\npub fn lib() {{}}\n"),
    )
    .unwrap();
    fs::write(
        root.join("src/private/notes.rs"),
        "fn private_canary() {}\n",
    )
    .unwrap();
    fs::write(root.join("src/Data.SQLite"), "sqlite_canary").unwrap();
    fs::write(
        root.join("src/restricted/inner.rs"),
        "fn restricted_canary() {}\n",
    )
    .unwrap();
    fs::write(root.join("Target/debug/out.rs"), "fn build_canary() {}\n").unwrap();
    let (url, requests) = serve();
    let config = base.join("config");
    fs::create_dir_all(&config).unwrap();
    let patterns = exclude
        .iter()
        .map(|p| format!("{p:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        config.join("settings.toml"),
        format!("[ai]\nbase_url = \"{url}\"\nmodel = \"m\"\nexclude = [{patterns}]\n"),
    )
    .unwrap();
    let mut ide = Ide::new(IdeOptions::new(ConfigPaths::at(&config)));
    ide.open_workspace(&root.join("src/restricted")).unwrap();
    ide.set_workspace_sharing(false).unwrap();
    ide.open_workspace(&root).unwrap();
    let ai = ide.settings().ai.clone().expect("the [ai] settings load");
    assert_eq!(ai.exclude.len(), exclude.len());
    let registry = AiRegistry::new(
        ai.to_config().unwrap(),
        default_factory(),
        Arc::new(|_| None),
    )
    .unwrap();
    let service = AiService::new(registry, SchedulerLimits::default(), Arc::new(|| {}));
    Fixture {
        _dir: dir,
        root,
        ide,
        service,
        requests,
    }
}

impl Fixture {
    fn prepare(&self, context: &[ContextRequest]) -> Result<Prepared, AiError> {
        self.service.prepare_with(
            &self.ide,
            Purpose::Chat,
            Instruction::Explain,
            context,
            &[],
            ContextBudget::default(),
        )
    }

    fn selection(&mut self, path: &str) -> ContextRequest {
        let doc = self.ide.open_file(&self.root.join(path)).unwrap();
        self.ide.select_all(doc);
        ContextRequest::Selection {
            document: doc.as_u64(),
        }
    }

    fn file(&self, path: &str) -> ContextRequest {
        ContextRequest::File {
            path: self.root.join(path),
        }
    }

    /// Send and wait for the request to finish; returns what the fixture
    /// server received.
    fn send(&mut self, prepared: Prepared) -> Received {
        let job = self
            .service
            .send(&self.ide, prepared, Instant::now())
            .unwrap();
        let received = self
            .requests
            .recv_timeout(Duration::from_secs(10))
            .expect("the request reaches the fixture");
        let deadline = Instant::now() + Duration::from_secs(10);
        'done: loop {
            for (id, event) in self.service.poll(&self.ide, Instant::now()) {
                if id == job && event.is_terminal() {
                    assert!(matches!(event, AiEvent::Finished), "{event:?}");
                    break 'done;
                }
            }
            assert!(Instant::now() < deadline, "no terminal event");
            thread::sleep(Duration::from_millis(2));
        }
        received
    }

    fn assert_nothing_sent(&self) {
        assert!(
            self.requests
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "no request may reach the network"
        );
    }
}

fn text(received: &Received) -> String {
    String::from_utf8(received.body.clone()).unwrap()
}

#[test]
fn the_wire_body_is_the_previewed_body_and_carries_no_synthetic_secret() {
    let mut f = fixture(&[]);
    let selection = f.selection("src/main.rs");
    let attached = f.file("src/lib.rs");
    let prepared = f.prepare(&[selection, attached]).unwrap();
    let previewed = prepared.body.clone();
    let preview = prepared.preview();
    assert!(
        preview.contains("1 secret-looking value(s) replaced"),
        "{preview}"
    );
    assert!(
        preview.contains("2 secret-looking value(s) replaced"),
        "{preview}"
    );
    let received = f.send(prepared);

    assert_eq!(
        received.body,
        previewed.as_bytes(),
        "byte for byte as previewed"
    );
    assert!(received.head.starts_with("post /v1/chat/completions"));
    assert!(
        !received.head.contains("authorization"),
        "no key configured, none sent"
    );
    let body = text(&received);
    for secret in [ASSIGNED, PEM_LINE] {
        assert!(!body.contains(secret), "{secret} leaked: {body}");
    }
    assert!(body.contains("[REDACTED"));
    assert!(body.contains("helper();") && body.contains("pub fn lib()"));
}

#[test]
fn excluded_ignored_and_restricted_files_never_reach_the_request() {
    let mut f = fixture(&["PRIVATE", "*.sqlite"]);
    // Each source on its own: nothing is left to send.
    let private = f.selection("src/private/notes.rs");
    for request in [
        private.clone(),
        f.file("src/private/notes.rs"),
        f.file("src/Private/notes.rs"),
        f.file("src/Data.SQLite"),
        f.file("Target/debug/out.rs"),
    ] {
        match f.prepare(std::slice::from_ref(&request)) {
            Err(AiError::NoContext(why)) => assert!(why.contains("nothing can be shared"), "{why}"),
            other => panic!("{request:?}: expected a refusal, got {other:?}"),
        }
    }
    // A folder whose own sharing decision is "off" stays out even though
    // the open parent allows sharing.
    let restricted = f.file("src/restricted/inner.rs");
    assert!(f.prepare(std::slice::from_ref(&restricted)).is_err());

    // Mixed with an allowed source, the excluded ones are listed as left
    // out and their content is not on the wire.
    let allowed = f.file("src/lib.rs");
    let prepared = f
        .prepare(&[
            allowed,
            private,
            f.file("src/Data.SQLite"),
            f.file("Target/debug/out.rs"),
        ])
        .unwrap();
    let preview = prepared.preview();
    assert!(
        preview.contains("excluded from AI by the `PRIVATE` setting"),
        "{preview}"
    );
    assert!(preview.contains("`*.sqlite`"), "{preview}");
    let body = text(&f.send(prepared));
    for canary in [
        "private_canary",
        "sqlite_canary",
        "build_canary",
        "restricted_canary",
    ] {
        assert!(!body.contains(canary), "{canary} leaked");
    }
    assert!(body.contains("pub fn lib()"));
}

#[test]
fn a_preview_changed_after_it_was_built_is_refused_before_any_connection() {
    let mut f = fixture(&[]);
    let selection = f.selection("src/lib.rs");
    let original = f.prepare(std::slice::from_ref(&selection)).unwrap();

    let mut body = original.clone();
    body.body.push(' ');
    let mut request = original.clone();
    request.request.messages[0]
        .content
        .push_str("\nextra unreviewed text");
    let mut operations = original.clone();
    operations
        .operations
        .push(ide_core::ai::permission::Operation::ShareDebuggerState);
    let mut route = original.clone();
    route.route.route.model = ide_core::ai::registry::ModelId::new("other").unwrap();
    for (what, changed) in [
        ("body", body),
        ("request", request),
        ("operations", operations),
        ("route", route),
    ] {
        match f.service.send(&f.ide, changed, Instant::now()) {
            Err(AiError::Stale(_)) | Err(AiError::Denied(_)) => {}
            other => panic!("{what}: expected a refusal, got {other:?}"),
        }
    }
    f.assert_nothing_sent();
    assert!(f.service.audit().next().is_none(), "refusals are not sends");

    // The untouched preview still sends, exactly as shown.
    let previewed = original.body.clone();
    assert_eq!(f.send(original).body, previewed.as_bytes());
}

#[test]
fn disabled_ai_revoked_sharing_and_a_provider_change_send_nothing() {
    let mut f = fixture(&[]);
    let selection = f.selection("src/lib.rs");

    let prepared = f.prepare(std::slice::from_ref(&selection)).unwrap();
    f.service.set_enabled(false);
    assert!(matches!(
        f.service.send(&f.ide, prepared, Instant::now()),
        Err(AiError::Disabled)
    ));
    assert!(matches!(
        f.prepare(std::slice::from_ref(&selection)),
        Err(AiError::Disabled)
    ));
    f.service.set_enabled(true);

    let prepared = f.prepare(std::slice::from_ref(&selection)).unwrap();
    let config = f.ide.settings().ai.clone().unwrap().to_config().unwrap();
    f.service.set_config(config).unwrap();
    assert!(matches!(
        f.service.send(&f.ide, prepared, Instant::now()),
        Err(AiError::Stale(_))
    ));

    let prepared = f.prepare(std::slice::from_ref(&selection)).unwrap();
    f.ide.set_workspace_sharing(false).unwrap();
    assert!(f.service.send(&f.ide, prepared, Instant::now()).is_err());
    assert!(f.prepare(std::slice::from_ref(&selection)).is_err());
    f.assert_nothing_sent();
}
