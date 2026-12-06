//! Lazy, shared language-service lifecycle.
//!
//! One service exists per `(workspace root, server id)`. A service starts when
//! the first document that needs it is opened, is shared by every compatible
//! document, and is shut down only after it has had no documents for
//! [`ResourcePolicy::idle_grace`]. Crashed services restart with backoff while
//! documents still need them. Document text is never owned here: buffers
//! live in the core and survive any service eviction.
//!
//! The manager never blocks the caller except in [`LanguageServiceManager::shutdown_all`].
//! All server output is delivered through [`LanguageServiceManager::poll`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ide_text::{AppliedChange, Utf16Position};
use lsp_types::{
    ClientCapabilities, CodeActionCapabilityResolveSupport, CodeActionClientCapabilities,
    CodeActionKindLiteralSupport, CodeActionLiteralSupport, CompletionClientCapabilities,
    CompletionItemCapability, CompletionItemCapabilityResolveSupport, Diagnostic,
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DidSaveTextDocumentParams, FailureHandlingKind, GeneralClientCapabilities, GotoCapability,
    HoverClientCapabilities, InitializeParams, InitializeResult, MarkupKind,
    ParameterInformationSettings, Position, PositionEncodingKind,
    PublishDiagnosticsClientCapabilities, Range, RenameClientCapabilities, ServerCapabilities,
    SignatureHelpClientCapabilities, SignatureInformationSettings, TextDocumentClientCapabilities,
    TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem,
    TextDocumentSyncCapability, TextDocumentSyncClientCapabilities, TextDocumentSyncKind, Uri,
    VersionedTextDocumentIdentifier, WorkspaceClientCapabilities, WorkspaceEditClientCapabilities,
    WorkspaceFolder,
};
use serde_json::Value;

use ide_process::Supervisor;

use super::client::{ClientError, LspClient, PendingKind, TransportEvent, TransportLimits};
use super::inbox::{InboundBudget, Inbox, Terminal};
use super::semantic::{SemanticOp, SemanticRequest, SemanticResponse, TriggerCharacters};
use super::{ServerConfig, path_to_uri};
use crate::{Capability, CapabilitySet};

/// Resource policy for language services. Values are deliberately modest;
/// see the lazy-loading documentation for the rationale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourcePolicy {
    /// How long a service with no open documents keeps running, so rapid tab
    /// switching does not cause restart churn.
    pub idle_grace: Duration,
    /// Soft cap on concurrently running services. When reached, the
    /// longest-idle service is stopped first; services with open documents
    /// are never evicted to satisfy the cap.
    pub max_running: usize,
    /// Automatic restarts after crashes before giving up.
    pub max_restarts: u32,
    pub restart_backoff: Duration,
    pub init_timeout: Duration,
    pub request_timeout: Duration,
    pub shutdown_timeout: Duration,
    /// Queue and message limits of each connection.
    pub transport: TransportLimits,
    /// Inbound message memory shared by every connection (each connection
    /// also has its own limit in [`TransportLimits`]).
    pub max_inbound_bytes: usize,
    /// Events handled per [`LanguageServiceManager::poll`], shared fairly
    /// between services. Remaining events wait for the next poll.
    pub max_events_per_poll: usize,
    /// Cooperative time budget for handling events in one poll: checked
    /// between events, so one expensive event can overrun it. Not a
    /// frame-time guarantee.
    pub poll_budget: Duration,
}

impl Default for ResourcePolicy {
    fn default() -> Self {
        Self {
            idle_grace: Duration::from_secs(30),
            max_running: 4,
            max_restarts: 3,
            restart_backoff: Duration::from_secs(2),
            init_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_secs(2),
            transport: TransportLimits::default(),
            max_inbound_bytes: 256 * 1024 * 1024,
            max_events_per_poll: 256,
            poll_budget: Duration::from_millis(4),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ServiceKey {
    pub root: PathBuf,
    pub server_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceState {
    Starting,
    Running,
    Stopping,
    Stopped,
    /// Crashed; restarts at `restart_at` if documents still need it.
    Crashed {
        message: String,
    },
    /// Will not be restarted automatically (missing binary, repeated crashes,
    /// failed initialisation).
    Failed {
        message: String,
    },
}

impl ServiceState {
    pub fn label(&self) -> &'static str {
        match self {
            ServiceState::Starting => "starting",
            ServiceState::Running => "running",
            ServiceState::Stopping => "stopping",
            ServiceState::Stopped => "stopped",
            ServiceState::Crashed { .. } => "crashed",
            ServiceState::Failed { .. } => "unavailable",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServiceStatus {
    pub key: ServiceKey,
    pub state: ServiceState,
    pub documents: usize,
    pub pid: Option<u32>,
    pub capabilities: CapabilitySet,
}

#[derive(Debug, Clone)]
pub enum ManagerEvent {
    /// The server is initialised. Send `didOpen` for every document returned
    /// by [`LanguageServiceManager::documents_awaiting_open`].
    Ready { key: ServiceKey },
    StateChanged {
        key: ServiceKey,
        state: ServiceState,
    },
    Diagnostics {
        key: ServiceKey,
        uri: Uri,
        version: Option<i32>,
        diagnostics: Vec<Diagnostic>,
    },
    /// The answer to [`LanguageServiceManager::request`], or why there is
    /// none (cancelled, timed out, server gone). Every request completes
    /// exactly once.
    Semantic {
        tag: u64,
        op: SemanticOp,
        /// The service generation that answered; compare with the one
        /// recorded when the request was sent.
        generation: u64,
        result: Result<SemanticResponse, String>,
    },
    /// `window/showMessage` from the server.
    Message { key: ServiceKey, message: String },
}

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("language service is unavailable: {0}")]
    Unavailable(String),
    #[error("language service is not ready")]
    NotReady,
    #[error("the language server does not support {0}")]
    Unsupported(&'static str),
    #[error(
        "the limit of {0} running language services is reached and every one is in use; close files using another language or raise the limit in your profile"
    )]
    LimitReached(usize),
    #[error(transparent)]
    Client(#[from] ClientError),
}

#[derive(Debug)]
struct TrackedDocument {
    uri: Uri,
    language_id: String,
    version: i32,
    opened_on_server: bool,
}

#[derive(Debug)]
struct Service {
    config: ServerConfig,
    state: ServiceState,
    client: Option<LspClient>,
    generation: u64,
    /// Keyed by the URI string: `Uri` caches parsed parts internally and is
    /// not a suitable map key.
    documents: HashMap<String, TrackedDocument>,
    idle_since: Option<Instant>,
    restarts: u32,
    restart_at: Option<Instant>,
    started_at: Instant,
    stop_deadline: Option<Instant>,
    capabilities: Option<ServerCapabilities>,
    /// Events from this generation's connection (bounded in count and
    /// bytes, per service so one noisy server cannot starve another). A
    /// new generation gets a new inbox, so late messages from a retired
    /// connection can never be read.
    inbox: Arc<Inbox>,
}

impl Drop for Service {
    fn drop(&mut self) {
        // Wake and stop the reader if it is waiting for room.
        self.inbox.cancel();
    }
}

/// Retire a service's connection: kill the process, stop its reader and
/// complete every outstanding request exactly once with `reason`.
fn retire(service: &mut Service, reason: &str, events: &mut Vec<ManagerEvent>) {
    if let Some(client) = service.client.take() {
        client.kill();
        for kind in client.take_all_pending() {
            if let PendingKind::Semantic { tag, op } = kind {
                events.push(ManagerEvent::Semantic {
                    tag,
                    op,
                    generation: service.generation,
                    result: Err(reason.to_owned()),
                });
            }
        }
    }
    service.inbox.cancel();
}

impl Service {
    fn sync_kind(&self) -> TextDocumentSyncKind {
        match self
            .capabilities
            .as_ref()
            .and_then(|c| c.text_document_sync.as_ref())
        {
            Some(TextDocumentSyncCapability::Kind(kind)) => *kind,
            Some(TextDocumentSyncCapability::Options(options)) => {
                options.change.unwrap_or(TextDocumentSyncKind::NONE)
            }
            None => TextDocumentSyncKind::NONE,
        }
    }

    fn capability_set(&self) -> CapabilitySet {
        let Some(caps) = &self.capabilities else {
            return CapabilitySet::empty();
        };
        let mut set = CapabilitySet::empty().with(Capability::Diagnostics);
        for (op, capability) in [
            (SemanticOp::Definition, Capability::Definition),
            (SemanticOp::Hover, Capability::Hover),
            (SemanticOp::Completion, Capability::Completion),
            (SemanticOp::References, Capability::References),
            (SemanticOp::Rename, Capability::Rename),
            (SemanticOp::Formatting, Capability::Formatting),
            (SemanticOp::CodeActions, Capability::CodeActions),
            (SemanticOp::SignatureHelp, Capability::SignatureHelp),
        ] {
            if op.supported_by(caps) {
                set.insert(capability);
            }
        }
        set
    }
}

/// No open documents and no outstanding requests (operation leases).
fn is_idle(service: &Service) -> bool {
    service.documents.is_empty()
        && service
            .client
            .as_ref()
            .is_none_or(|c| c.pending_count() == 0)
}

/// Uptime after which a crash no longer counts towards `max_restarts`.
const STABLE_RUN: Duration = Duration::from_secs(120);

type Waker = Arc<dyn Fn() + Send + Sync>;

pub struct LanguageServiceManager {
    policy: ResourcePolicy,
    services: HashMap<ServiceKey, Service>,
    waker: Waker,
    /// Round-robin start position for fair polling.
    poll_cursor: usize,
    /// Events left in a queue after the last poll's budget ran out.
    backlog: bool,
    /// Completions produced outside `poll` (cancellation, restart, stop),
    /// delivered by the next `poll`.
    outbox: Vec<ManagerEvent>,
    /// Inbound memory shared by every connection.
    inbound: Arc<InboundBudget>,
    next_generation: u64,
    spawn_count: u64,
    supervisor: Supervisor,
}

impl std::fmt::Debug for LanguageServiceManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LanguageServiceManager")
            .field("policy", &self.policy)
            .field("services", &self.services.len())
            .finish()
    }
}

impl LanguageServiceManager {
    /// `waker` is invoked from transport threads whenever an event is queued,
    /// so a UI can schedule a `poll` without busy-waiting.
    pub fn new(policy: ResourcePolicy, waker: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            inbound: InboundBudget::new(policy.max_inbound_bytes),
            policy,
            services: HashMap::new(),
            poll_cursor: 0,
            backlog: false,
            outbox: Vec::new(),
            waker: Arc::new(waker),
            next_generation: 0,
            spawn_count: 0,
            supervisor: Supervisor::new(),
        }
    }

    pub fn policy(&self) -> &ResourcePolicy {
        &self.policy
    }

    pub fn set_policy(&mut self, policy: ResourcePolicy) {
        self.policy = policy;
    }

    /// The shared inbound memory budget (instrumentation and tests).
    pub fn inbound_budget(&self) -> &Arc<InboundBudget> {
        &self.inbound
    }

    /// Number of server processes started since creation (instrumentation).
    pub fn spawn_count(&self) -> u64 {
        self.spawn_count
    }

    pub fn statuses(&self) -> Vec<ServiceStatus> {
        let mut statuses: Vec<_> = self
            .services
            .iter()
            .map(|(key, service)| ServiceStatus {
                key: key.clone(),
                state: service.state.clone(),
                documents: service.documents.len(),
                pid: service.client.as_ref().and_then(LspClient::pid),
                capabilities: service.capability_set(),
            })
            .collect();
        statuses.sort_by(|a, b| a.key.cmp(&b.key));
        statuses
    }

    pub fn status(&self, key: &ServiceKey) -> Option<ServiceStatus> {
        self.statuses().into_iter().find(|s| &s.key == key)
    }

    /// Process ids of running servers, for process-tree measurements.
    pub fn pids(&self) -> Vec<u32> {
        self.services
            .values()
            .filter_map(|s| s.client.as_ref().and_then(LspClient::pid))
            .collect()
    }

    /// Register a document with the service for `key`, starting the service
    /// if needed. If the server is already initialised, `didOpen` is sent
    /// immediately using `text`; otherwise it is sent after `Ready`.
    pub fn open_document(
        &mut self,
        key: &ServiceKey,
        config: &ServerConfig,
        uri: Uri,
        language_id: &str,
        version: i32,
        text: impl FnOnce() -> String,
    ) -> Result<(), ServiceError> {
        if let Some(service) = self.services.get(key)
            && let ServiceState::Failed { message } = &service.state
        {
            return Err(ServiceError::Unavailable(message.clone()));
        }
        if !self.services.contains_key(key) {
            self.make_room()?;
            let service = self.start(key, config)?;
            self.services.insert(key.clone(), service);
        }
        let service = self.services.get_mut(key).expect("inserted above");
        service.idle_since = None;
        service.documents.insert(
            uri.as_str().to_owned(),
            TrackedDocument {
                uri: uri.clone(),
                language_id: language_id.to_owned(),
                version,
                opened_on_server: false,
            },
        );
        if service.state == ServiceState::Running {
            self.send_open(key, &uri, version, text())?;
        }
        Ok(())
    }

    /// Documents registered with `key` whose `didOpen` has not been sent.
    pub fn documents_awaiting_open(&self, key: &ServiceKey) -> Vec<Uri> {
        self.services.get(key).map_or_else(Vec::new, |service| {
            service
                .documents
                .values()
                .filter(|d| !d.opened_on_server)
                .map(|d| d.uri.clone())
                .collect()
        })
    }

    /// Send `didOpen` for a registered document.
    pub fn send_open(
        &mut self,
        key: &ServiceKey,
        uri: &Uri,
        version: i32,
        text: String,
    ) -> Result<(), ServiceError> {
        let service = self.services.get_mut(key).ok_or(ServiceError::NotReady)?;
        let client = service.client.as_ref().ok_or(ServiceError::NotReady)?;
        let document = service
            .documents
            .get_mut(uri.as_str())
            .ok_or(ServiceError::NotReady)?;
        client.notify(
            "textDocument/didOpen",
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: document.language_id.clone(),
                    version,
                    text,
                },
            },
        )?;
        document.version = version;
        document.opened_on_server = true;
        Ok(())
    }

    /// Forward edits. Uses incremental sync when the server supports it;
    /// otherwise `full_text` is called once to produce the whole document.
    pub fn change_document(
        &mut self,
        key: &ServiceKey,
        uri: &Uri,
        version: i32,
        changes: &[AppliedChange],
        full_text: impl FnOnce() -> String,
    ) -> Result<(), ServiceError> {
        let Some(service) = self.services.get_mut(key) else {
            return Ok(());
        };
        let sync = service.sync_kind();
        let Some(document) = service.documents.get_mut(uri.as_str()) else {
            return Ok(());
        };
        document.version = version;
        if !document.opened_on_server || sync == TextDocumentSyncKind::NONE {
            // The pending didOpen will carry the latest text.
            return Ok(());
        }
        let Some(client) = &service.client else {
            return Ok(());
        };
        let content_changes = if sync == TextDocumentSyncKind::INCREMENTAL {
            changes
                .iter()
                .map(|change| TextDocumentContentChangeEvent {
                    range: Some(Range::new(
                        lsp_position(change.start_utf16),
                        lsp_position(change.old_end_utf16),
                    )),
                    range_length: None,
                    text: change.inserted_text.clone(),
                })
                .collect()
        } else {
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: full_text(),
            }]
        };
        client.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version,
                },
                content_changes,
            },
        )?;
        Ok(())
    }

    pub fn save_document(&mut self, key: &ServiceKey, uri: &Uri) {
        if let Some(service) = self.services.get(key)
            && let (Some(client), Some(doc)) =
                (&service.client, service.documents.get(uri.as_str()))
            && doc.opened_on_server
        {
            let _ = client.notify(
                "textDocument/didSave",
                DidSaveTextDocumentParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    text: None,
                },
            );
        }
    }

    /// Unregister a document. The service keeps running for the idle grace
    /// period after its last document closes.
    pub fn close_document(&mut self, key: &ServiceKey, uri: &Uri) {
        let Some(service) = self.services.get_mut(key) else {
            return;
        };
        if let Some(document) = service.documents.remove(uri.as_str())
            && document.opened_on_server
            && let Some(client) = &service.client
        {
            let _ = client.notify(
                "textDocument/didClose",
                DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                },
            );
        }
        if service.documents.is_empty() {
            service.idle_since = Some(Instant::now());
        }
    }

    /// The generation of the running process for `key`. Results carry the
    /// generation that produced them; a restart changes it.
    pub fn generation(&self, key: &ServiceKey) -> Option<u64> {
        self.services.get(key).map(|s| s.generation)
    }

    /// Cancel an outstanding semantic request (`$/cancelRequest`); a late
    /// answer is dropped. The request completes with "cancelled" in the
    /// next poll. Does nothing if it already completed.
    pub fn cancel(&mut self, key: &ServiceKey, tag: u64) {
        let Some(service) = self.services.get(key) else {
            return;
        };
        let Some(client) = &service.client else {
            return;
        };
        for op in client.cancel_semantic(tag) {
            // Completed here, exactly once; reported by the next poll.
            self.outbox.push(ManagerEvent::Semantic {
                tag,
                op,
                generation: service.generation,
                result: Err("cancelled".into()),
            });
        }
    }

    /// Whether the running server for `key` supports `op` (advertised in
    /// its capabilities). `false` while it is starting.
    pub fn supports(&self, key: &ServiceKey, op: SemanticOp) -> bool {
        self.services
            .get(key)
            .and_then(|s| s.capabilities.as_ref())
            .is_some_and(|caps| op.supported_by(caps))
    }

    /// Characters that start completion or signature help on this server.
    pub fn trigger_characters(&self, key: &ServiceKey) -> TriggerCharacters {
        self.services
            .get(key)
            .and_then(|s| s.capabilities.as_ref())
            .map(TriggerCharacters::from_capabilities)
            .unwrap_or_default()
    }

    /// Send a semantic request about `uri`; the answer arrives as
    /// [`ManagerEvent::Semantic`] with the same `tag`. Refused without
    /// sending anything if the server did not advertise it. Returns the
    /// generation of the service that will answer.
    pub fn request(
        &mut self,
        key: &ServiceKey,
        uri: &Uri,
        request: &SemanticRequest,
        tag: u64,
    ) -> Result<u64, ServiceError> {
        let service = self.services.get_mut(key).ok_or(ServiceError::NotReady)?;
        if service.state != ServiceState::Running {
            return Err(ServiceError::NotReady);
        }
        let op = request.op();
        if !service
            .capabilities
            .as_ref()
            .is_some_and(|caps| op.supported_by(caps))
        {
            return Err(ServiceError::Unsupported(op.label()));
        }
        let client = service.client.as_mut().ok_or(ServiceError::NotReady)?;
        client.request(
            op.method(),
            request.params(uri),
            PendingKind::Semantic { tag, op },
        )?;
        Ok(service.generation)
    }

    /// Stop a service now, regardless of open documents (for example when
    /// workspace trust is revoked). Documents stay registered as closed.
    pub fn stop(&mut self, key: &ServiceKey) {
        if let Some(service) = self.services.get_mut(key) {
            service.documents.clear();
            service.idle_since = Some(Instant::now());
        }
        self.begin_stop(key, Instant::now());
    }

    /// Begin stopping every service (workspace switch). Does not wait:
    /// stragglers are killed by [`poll`](Self::poll) after the shutdown
    /// timeout.
    pub fn stop_all(&mut self) {
        let keys: Vec<_> = self.services.keys().cloned().collect();
        for key in keys {
            self.stop(&key);
        }
    }

    /// Use `config` for the service at `key` from now on. A running service
    /// whose configuration changed (for example the interpreter its
    /// settings name) is restarted; other services are untouched.
    pub fn reconfigure(
        &mut self,
        key: &ServiceKey,
        config: &ServerConfig,
    ) -> Result<(), ServiceError> {
        let Some(service) = self.services.get_mut(key) else {
            return Ok(());
        };
        if &service.config == config {
            return Ok(());
        }
        service.config = config.clone();
        self.restart(key)
    }

    /// Restart a failed or crashed service on explicit user request.
    pub fn restart(&mut self, key: &ServiceKey) -> Result<(), ServiceError> {
        let Some(service) = self.services.get_mut(key) else {
            return Ok(());
        };
        retire(
            service,
            "the language server was restarted",
            &mut self.outbox,
        );
        service.state = ServiceState::Stopped;
        service.restarts = 0;
        for document in service.documents.values_mut() {
            document.opened_on_server = false;
        }
        if !service.documents.is_empty() {
            let config = service.config.clone();
            let documents = std::mem::take(&mut service.documents);
            let mut fresh = self.start(key, &config)?;
            fresh.documents = documents;
            self.services.insert(key.clone(), fresh);
        }
        Ok(())
    }

    /// Drain transport events and apply lifecycle timers. Call from the UI
    /// loop whenever the waker fires, and periodically for idle eviction.
    pub fn poll(&mut self, now: Instant) -> Vec<ManagerEvent> {
        let mut events = std::mem::take(&mut self.outbox);
        let started = Instant::now();
        let mut keys: Vec<ServiceKey> = self.services.keys().cloned().collect();
        keys.sort();
        // Terminal states first, outside the queues: a full queue cannot
        // hide a dead connection.
        for key in &keys {
            let terminal = self.services.get(key).and_then(|s| s.inbox.take_terminal());
            if let Some(terminal) = terminal {
                self.handle_terminal(key, terminal, &mut events);
            }
        }
        if !keys.is_empty() {
            let rotation = self.poll_cursor % keys.len();
            keys.rotate_left(rotation);
        }
        self.poll_cursor = self.poll_cursor.wrapping_add(1);
        let mut handled = 0;
        // Cooperative budget: checked between events, so one expensive
        // event may overrun it; payloads are decoded on reader threads.
        'fair: loop {
            let mut progressed = false;
            for key in &keys {
                if handled >= self.policy.max_events_per_poll
                    || started.elapsed() >= self.policy.poll_budget
                {
                    break 'fair;
                }
                let next = self
                    .services
                    .get(key)
                    .and_then(|s| s.inbox.pop().map(|e| (s.generation, e)));
                if let Some((generation, (event, reservation))) = next {
                    handled += 1;
                    progressed = true;
                    self.handle_transport(key, generation, event, &mut events);
                    // The event's memory is released once it is applied.
                    drop(reservation);
                }
            }
            if !progressed {
                break;
            }
        }
        self.backlog = self.services.values().any(|s| !s.inbox.is_empty());
        // Timers and control (timeouts, stop deadlines, restarts) run even
        // when a service is flooding.
        self.tick(now, &mut events);
        events
    }

    /// Whether events are still queued after the last poll's budget.
    pub fn has_backlog(&self) -> bool {
        self.backlog
    }

    /// The earliest instant at which [`poll`](Self::poll) has timer work to do.
    /// Includes request deadlines, so requests expire without any other
    /// poll or user input.
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.backlog || !self.outbox.is_empty() {
            return Some(Instant::now());
        }
        let lifecycle = self.services.values().filter_map(|s| match &s.state {
            ServiceState::Running if s.documents.is_empty() => {
                s.idle_since.map(|t| t + self.policy.idle_grace)
            }
            ServiceState::Stopping => s.stop_deadline,
            ServiceState::Crashed { .. } => s.restart_at,
            ServiceState::Starting => Some(s.started_at + self.policy.init_timeout),
            _ => None,
        });
        let requests = self.services.values().filter_map(|s| {
            s.client
                .as_ref()
                .and_then(LspClient::oldest_pending)
                .map(|sent| sent + self.policy.request_timeout)
        });
        lifecycle.chain(requests).min()
    }

    /// Stop every service, waiting at most `timeout` for orderly exits before
    /// killing the processes.
    pub fn shutdown_all(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut waiting = 0;
        for service in self.services.values_mut() {
            if let Some(client) = &mut service.client {
                if service.state == ServiceState::Running {
                    if client
                        .request("shutdown", Value::Null, PendingKind::Shutdown)
                        .is_ok()
                    {
                        waiting += 1;
                    }
                } else {
                    client.kill();
                }
                service.state = ServiceState::Stopping;
            }
        }
        while waiting > 0 && Instant::now() < deadline {
            let mut progressed = false;
            for service in self.services.values() {
                while let Some((event, _reservation)) = service.inbox.pop() {
                    progressed = true;
                    if let TransportEvent::Response {
                        kind: PendingKind::Shutdown,
                        ..
                    } = event
                    {
                        if let Some(client) = &service.client {
                            let _ = client.notify("exit", Value::Null);
                        }
                        waiting -= 1;
                    }
                }
            }
            if !progressed {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // Give servers that received `exit` a moment to terminate cleanly,
        // then kill whatever is left of every tree and wait (bounded) for
        // the supervisor to reap it.
        let grace_end = Instant::now() + Duration::from_millis(200).min(timeout);
        let outbox = &mut self.outbox;
        let clients: Vec<LspClient> = self
            .services
            .values_mut()
            .filter_map(|s| {
                s.state = ServiceState::Stopped;
                s.inbox.cancel();
                let client = s.client.take()?;
                // Every outstanding request completes exactly once.
                for kind in client.take_all_pending() {
                    if let PendingKind::Semantic { tag, op } = kind {
                        outbox.push(ManagerEvent::Semantic {
                            tag,
                            op,
                            generation: s.generation,
                            result: Err("shutting down".into()),
                        });
                    }
                }
                Some(client)
            })
            .collect();
        for client in &clients {
            client.wait_timeout(grace_end.saturating_duration_since(Instant::now()));
            client.kill();
        }
        let reap_deadline = deadline.max(Instant::now() + Duration::from_millis(500));
        for client in &clients {
            if !client.wait_timeout(reap_deadline.saturating_duration_since(Instant::now())) {
                log::warn!("language server {:?} was not reaped in time", client.pid());
            }
        }
        self.services.clear();
    }

    // ---- internals --------------------------------------------------------

    fn start(&mut self, key: &ServiceKey, config: &ServerConfig) -> Result<Service, ServiceError> {
        self.next_generation += 1;
        let generation = self.next_generation;
        let inbox = Inbox::new(
            self.policy.transport.max_queued_events,
            self.policy.transport.max_inbound_bytes,
            Arc::clone(&self.inbound),
            Arc::clone(&self.waker),
        );
        let spawned = LspClient::spawn(
            config,
            &key.root,
            &self.supervisor,
            generation,
            self.policy.transport,
            Arc::clone(&inbox),
        );
        let mut client = match spawned {
            Ok(client) => client,
            Err(err) => {
                let message = err.to_string();
                // Remember the failure so we do not retry on every open.
                self.services.insert(
                    key.clone(),
                    Service {
                        config: config.clone(),
                        state: ServiceState::Failed {
                            message: message.clone(),
                        },
                        client: None,
                        generation,
                        documents: HashMap::new(),
                        idle_since: None,
                        restarts: 0,
                        restart_at: None,
                        started_at: Instant::now(),
                        stop_deadline: None,
                        capabilities: None,
                        inbox,
                    },
                );
                return Err(ServiceError::Unavailable(message));
            }
        };
        self.spawn_count += 1;
        log::info!(
            "starting language server `{}` for {}",
            config.id,
            key.root.display()
        );
        client.request(
            "initialize",
            initialize_params(&key.root),
            PendingKind::Initialize,
        )?;
        Ok(Service {
            config: config.clone(),
            state: ServiceState::Starting,
            client: Some(client),
            generation,
            documents: HashMap::new(),
            idle_since: None,
            restarts: 0,
            restart_at: None,
            started_at: Instant::now(),
            stop_deadline: None,
            capabilities: None,
            inbox,
        })
    }

    /// Enforce `max_running` by stopping the longest-idle eligible service
    /// (no documents, no outstanding requests). If none is eligible, the
    /// new service is refused rather than exceeding the limit.
    fn make_room(&mut self) -> Result<(), ServiceError> {
        let running = self
            .services
            .values()
            .filter(|s| matches!(s.state, ServiceState::Starting | ServiceState::Running))
            .count();
        if running < self.policy.max_running {
            return Ok(());
        }
        let victim = self
            .services
            .iter()
            .filter(|(_, s)| s.state == ServiceState::Running && is_idle(s))
            .min_by_key(|(_, s)| s.idle_since)
            .map(|(k, _)| k.clone());
        match victim {
            Some(key) => {
                self.begin_stop(&key, Instant::now());
                Ok(())
            }
            None => {
                log::warn!(
                    "language service limit ({}) reached and every service is in use",
                    self.policy.max_running
                );
                Err(ServiceError::LimitReached(self.policy.max_running))
            }
        }
    }

    fn begin_stop(&mut self, key: &ServiceKey, now: Instant) {
        let deadline = now + self.policy.shutdown_timeout;
        let Some(service) = self.services.get_mut(key) else {
            return;
        };
        if let Some(client) = &mut service.client
            && client
                .request("shutdown", Value::Null, PendingKind::Shutdown)
                .is_ok()
        {
            service.state = ServiceState::Stopping;
            service.stop_deadline = Some(deadline);
        } else {
            retire(service, "the language server was stopped", &mut self.outbox);
            service.state = ServiceState::Stopped;
        }
    }

    fn handle_transport(
        &mut self,
        key: &ServiceKey,
        generation: u64,
        event: TransportEvent,
        events: &mut Vec<ManagerEvent>,
    ) {
        let Some(service) = self.services.get_mut(key) else {
            return;
        };
        if service.generation != generation {
            return; // stale event from a previous process
        }
        match event {
            TransportEvent::Response { kind, result, .. } => {
                match kind {
                    PendingKind::Initialize => match result.map_err(|e| e.message).and_then(|v| {
                        serde_json::from_value::<InitializeResult>(v).map_err(|e| e.to_string())
                    }) {
                        Ok(init)
                            if init.capabilities.position_encoding.as_ref().is_some_and(
                                |encoding| *encoding != PositionEncodingKind::UTF16,
                            ) =>
                        {
                            // Only UTF-16 is offered; positions in any other
                            // encoding would be misapplied, so refuse the server.
                            retire(service, "the language server was refused", events);
                            let state = ServiceState::Failed {
                                message: format!(
                                    "the server chose position encoding `{}`, but only UTF-16 was offered",
                                    init.capabilities
                                        .position_encoding
                                        .as_ref()
                                        .map_or("", |e| e.as_str())
                                ),
                            };
                            service.state = state.clone();
                            events.push(ManagerEvent::StateChanged {
                                key: key.clone(),
                                state,
                            });
                        }
                        Ok(init) => {
                            service.capabilities = Some(init.capabilities);
                            if let Some(client) = &service.client {
                                let _ = client.notify("initialized", serde_json::json!({}));
                            }
                            service.state = ServiceState::Running;
                            if service.documents.is_empty() {
                                service.idle_since = Some(Instant::now());
                            }
                            events.push(ManagerEvent::StateChanged {
                                key: key.clone(),
                                state: ServiceState::Running,
                            });
                            events.push(ManagerEvent::Ready { key: key.clone() });
                        }
                        Err(message) => {
                            retire(service, "the language server failed to initialise", events);
                            let state = ServiceState::Failed {
                                message: format!("initialisation failed: {message}"),
                            };
                            service.state = state.clone();
                            events.push(ManagerEvent::StateChanged {
                                key: key.clone(),
                                state,
                            });
                        }
                    },
                    PendingKind::Shutdown => {
                        if let Some(client) = &service.client {
                            let _ = client.notify("exit", Value::Null);
                        }
                    }
                    // Decoded by the reader into `TransportEvent::Semantic`.
                    PendingKind::Semantic { .. } => {}
                }
            }
            TransportEvent::Semantic { tag, op, result } => {
                events.push(ManagerEvent::Semantic {
                    tag,
                    op,
                    generation,
                    result,
                });
            }
            TransportEvent::Diagnostics(params) => {
                events.push(ManagerEvent::Diagnostics {
                    key: key.clone(),
                    uri: super::uri::normalize_uri(params.uri),
                    version: params.version,
                    diagnostics: params.diagnostics,
                });
            }
            TransportEvent::Notification(notification) => {
                if notification.method == "window/showMessage"
                    && let Some(message) =
                        notification.params.get("message").and_then(Value::as_str)
                {
                    events.push(ManagerEvent::Message {
                        key: key.clone(),
                        message: message.to_owned(),
                    });
                }
            }
        }
    }

    /// How a connection ended, reported out of band so it is seen even
    /// when the event queue is full. Queued events of that connection are
    /// discarded (their memory released) and every outstanding request is
    /// completed with an error.
    fn handle_terminal(
        &mut self,
        key: &ServiceKey,
        terminal: Terminal,
        events: &mut Vec<ManagerEvent>,
    ) {
        let policy = self.policy.clone();
        let Some(service) = self.services.get_mut(key) else {
            return;
        };
        let stderr = service
            .client
            .as_ref()
            .map(|c| c.stderr_tail().join("\n"))
            .unwrap_or_default();
        for document in service.documents.values_mut() {
            document.opened_on_server = false;
        }
        let (exit, protocol_error) = match terminal {
            Terminal::StartFailed { message } => {
                // Never started: not a crash, so no automatic restart.
                retire(service, &message, events);
                self.spawn_count = self.spawn_count.saturating_sub(1);
                let state = ServiceState::Failed { message };
                service.state = state.clone();
                events.push(ManagerEvent::StateChanged {
                    key: key.clone(),
                    state,
                });
                return;
            }
            Terminal::Closed { status, error } => (status, error),
        };
        retire(service, "the language server connection closed", events);
        let state = if service.state == ServiceState::Stopping {
            ServiceState::Stopped
        } else {
            // A server that ran stably for a while gets a fresh budget;
            // one that crashes right after start (e.g. on didOpen) does not.
            if service.started_at.elapsed() >= STABLE_RUN {
                service.restarts = 0;
            }
            service.restarts += 1;
            let status = exit.unwrap_or_else(|| "unknown status".to_owned());
            let mut message = match &protocol_error {
                Some(error) => format!("language server connection closed: {error}"),
                None => format!("language server exited unexpectedly ({status})"),
            };
            // The first meaningful stderr line usually names the cause
            // (e.g. a missing toolchain component or a panic message).
            if let Some(first) = stderr.lines().map(str::trim).find(|l| !l.is_empty()) {
                message.push_str(": ");
                message.push_str(first);
            }
            log::warn!("{message}\n{stderr}");
            if service.restarts <= policy.max_restarts && !service.documents.is_empty() {
                service.restart_at =
                    Some(Instant::now() + policy.restart_backoff * service.restarts);
                ServiceState::Crashed { message }
            } else {
                ServiceState::Failed { message }
            }
        };
        service.state = state.clone();
        events.push(ManagerEvent::StateChanged {
            key: key.clone(),
            state,
        });
    }

    fn tick(&mut self, now: Instant, events: &mut Vec<ManagerEvent>) {
        let policy = self.policy.clone();
        let mut to_stop = Vec::new();
        let mut to_restart = Vec::new();
        let mut to_remove = Vec::new();
        let next_generation = &mut self.next_generation;
        for (key, service) in &mut self.services {
            // A refused message broke ordered document sync: restart and
            // reopen documents from current snapshots instead of letting
            // the server work on text that silently diverged.
            if matches!(
                service.state,
                ServiceState::Running | ServiceState::Starting
            ) && service.client.as_ref().is_some_and(LspClient::sync_lost)
            {
                retire(
                    service,
                    "the language server fell behind and is being restarted",
                    events,
                );
                for document in service.documents.values_mut() {
                    document.opened_on_server = false;
                }
                service.restarts += 1;
                let message =
                    "language server fell behind; restarting it to resynchronise".to_owned();
                let state =
                    if service.restarts <= policy.max_restarts && !service.documents.is_empty() {
                        service.restart_at = Some(now);
                        ServiceState::Crashed { message }
                    } else {
                        ServiceState::Failed { message }
                    };
                service.state = state.clone();
                // Late events of the old connection are ignored.
                *next_generation += 1;
                service.generation = *next_generation;
                events.push(ManagerEvent::StateChanged {
                    key: key.clone(),
                    state,
                });
                continue;
            }
            match &service.state {
                ServiceState::Running if is_idle(service) => {
                    if service
                        .idle_since
                        .is_some_and(|since| now.duration_since(since) >= policy.idle_grace)
                    {
                        to_stop.push(key.clone());
                    }
                }
                ServiceState::Stopping => {
                    if service.stop_deadline.is_some_and(|d| now >= d) {
                        retire(service, "the language server was stopped", events);
                        service.state = ServiceState::Stopped;
                        events.push(ManagerEvent::StateChanged {
                            key: key.clone(),
                            state: ServiceState::Stopped,
                        });
                    }
                }
                ServiceState::Starting => {
                    if now.duration_since(service.started_at) > policy.init_timeout {
                        retire(service, "the language server did not start in time", events);
                        let state = ServiceState::Failed {
                            message: "language server did not finish initialising in time".into(),
                        };
                        service.state = state.clone();
                        events.push(ManagerEvent::StateChanged {
                            key: key.clone(),
                            state,
                        });
                    }
                }
                ServiceState::Crashed { .. } => {
                    if service.documents.is_empty() {
                        to_remove.push(key.clone());
                    } else if service.restart_at.is_some_and(|t| now >= t) {
                        to_restart.push(key.clone());
                    }
                }
                ServiceState::Stopped => {
                    if service.documents.is_empty() {
                        to_remove.push(key.clone());
                    } else {
                        // A document was opened while the service was stopping.
                        to_restart.push(key.clone());
                    }
                }
                _ => {}
            }
            if let Some(client) = &service.client {
                for (_, kind) in client.take_expired(now, policy.request_timeout) {
                    if let PendingKind::Semantic { tag, op } = kind {
                        events.push(ManagerEvent::Semantic {
                            tag,
                            op,
                            generation: service.generation,
                            result: Err("the language server did not answer in time".into()),
                        });
                    }
                }
            }
        }
        for key in to_stop {
            self.begin_stop(&key, now);
            if let Some(service) = self.services.get(&key) {
                events.push(ManagerEvent::StateChanged {
                    key,
                    state: service.state.clone(),
                });
            }
        }
        for key in to_remove {
            self.services.remove(&key);
        }
        for key in to_restart {
            let Some(mut old) = self.services.remove(&key) else {
                continue;
            };
            let restarts = old.restarts;
            let mut documents = std::mem::take(&mut old.documents);
            match self.start(&key, &old.config) {
                Ok(mut service) => {
                    for document in documents.values_mut() {
                        document.opened_on_server = false;
                    }
                    service.documents = documents;
                    service.restarts = restarts;
                    self.services.insert(key.clone(), service);
                    events.push(ManagerEvent::StateChanged {
                        key,
                        state: ServiceState::Starting,
                    });
                }
                Err(err) => {
                    if let Some(service) = self.services.get_mut(&key) {
                        service.documents = documents;
                    }
                    events.push(ManagerEvent::StateChanged {
                        key,
                        state: ServiceState::Failed {
                            message: err.to_string(),
                        },
                    });
                }
            }
        }
    }
}

impl Drop for LanguageServiceManager {
    fn drop(&mut self) {
        // Never leak server processes; LspClient::drop kills each one.
        self.services.clear();
    }
}

fn lsp_position(position: Utf16Position) -> Position {
    Position::new(position.line, position.character)
}

#[allow(deprecated)] // root_uri is deprecated but still read by many servers.
fn initialize_params(root: &std::path::Path) -> InitializeParams {
    let root_uri = path_to_uri(root);
    InitializeParams {
        process_id: Some(std::process::id()),
        root_uri: root_uri.clone(),
        workspace_folders: root_uri.map(|uri| {
            vec![WorkspaceFolder {
                uri,
                name: root
                    .file_name()
                    .map_or_else(|| "workspace".into(), |n| n.to_string_lossy().into_owned()),
            }]
        }),
        capabilities: ClientCapabilities {
            general: Some(GeneralClientCapabilities {
                position_encodings: Some(vec![PositionEncodingKind::UTF16]),
                ..Default::default()
            }),
            text_document: Some(text_document_capabilities()),
            workspace: Some(WorkspaceClientCapabilities {
                // Edits are reviewed and applied by the IDE; servers cannot
                // apply edits on their own or create, rename or delete files.
                apply_edit: Some(false),
                workspace_edit: Some(WorkspaceEditClientCapabilities {
                    document_changes: Some(true),
                    resource_operations: Some(Vec::new()),
                    failure_handling: Some(FailureHandlingKind::Abort),
                    normalizes_line_endings: Some(false),
                    change_annotation_support: None,
                }),
                configuration: Some(true),
                workspace_folders: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        client_info: Some(lsp_types::ClientInfo {
            name: "axiom".into(),
            version: Some(env!("CARGO_PKG_VERSION").into()),
        }),
        ..Default::default()
    }
}

/// What the editor can do with each semantic answer. Every capability
/// announced here is implemented; see the capability matrix in the docs.
fn text_document_capabilities() -> TextDocumentClientCapabilities {
    let markup = Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]);
    TextDocumentClientCapabilities {
        synchronization: Some(TextDocumentSyncClientCapabilities {
            did_save: Some(true),
            ..Default::default()
        }),
        publish_diagnostics: Some(PublishDiagnosticsClientCapabilities {
            version_support: Some(true),
            ..Default::default()
        }),
        definition: Some(GotoCapability {
            link_support: Some(true),
            ..Default::default()
        }),
        references: Some(Default::default()),
        hover: Some(HoverClientCapabilities {
            content_format: markup.clone(),
            ..Default::default()
        }),
        completion: Some(CompletionClientCapabilities {
            completion_item: Some(CompletionItemCapability {
                // Snippets are expanded to plain text (a documented subset),
                // so servers are asked for plain text in the first place.
                snippet_support: Some(false),
                documentation_format: markup.clone(),
                deprecated_support: Some(true),
                insert_replace_support: Some(true),
                resolve_support: Some(CompletionItemCapabilityResolveSupport {
                    properties: vec![
                        "documentation".into(),
                        "detail".into(),
                        "additionalTextEdits".into(),
                    ],
                }),
                label_details_support: Some(true),
                ..Default::default()
            }),
            context_support: Some(true),
            ..Default::default()
        }),
        signature_help: Some(SignatureHelpClientCapabilities {
            signature_information: Some(SignatureInformationSettings {
                documentation_format: markup,
                parameter_information: Some(ParameterInformationSettings {
                    label_offset_support: Some(true),
                }),
                active_parameter_support: Some(true),
            }),
            context_support: Some(true),
            ..Default::default()
        }),
        formatting: Some(Default::default()),
        rename: Some(RenameClientCapabilities {
            prepare_support: Some(true),
            ..Default::default()
        }),
        code_action: Some(CodeActionClientCapabilities {
            code_action_literal_support: Some(CodeActionLiteralSupport {
                code_action_kind: CodeActionKindLiteralSupport {
                    value_set: [
                        "",
                        "quickfix",
                        "refactor",
                        "refactor.extract",
                        "refactor.inline",
                        "refactor.rewrite",
                        "source",
                        "source.organizeImports",
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                },
            }),
            is_preferred_support: Some(true),
            disabled_support: Some(true),
            data_support: Some(true),
            resolve_support: Some(CodeActionCapabilityResolveSupport {
                properties: vec!["edit".into()],
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}
