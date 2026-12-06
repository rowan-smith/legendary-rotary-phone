//! Semantic editor features backed by language servers: completion, hover,
//! signature help, navigation, references, formatting, rename, code actions
//! and the workspace-wide problems list.
//!
//! Every request carries a [`RequestTicket`]; a superseded request of the
//! same kind is cancelled on the server, and an answer that no longer fits
//! the document (edited, closed, caret moved, server restarted, folder or
//! trust changed) is dropped. Edits from servers go through the shared
//! transaction engine: completion and formatting apply directly as one undo
//! step, rename and code actions are proposed for review.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ide_languages::lsp::ServiceKey;
use ide_languages::lsp::lsp_types::{
    self, CodeAction, CodeActionOrCommand, CompletionItem, CompletionItemKind, CompletionTextEdit,
    Documentation, HoverContents, InsertTextFormat, MarkedString, ParameterLabel,
    PrepareRenameResponse, Uri,
};
use ide_languages::lsp::semantic::{
    CompletionTrigger, SemanticOp, SemanticRequest, SemanticResponse, expand_snippet,
};
use ide_languages::lsp::uri_to_path;
use ide_text::{Selection, Utf16Position};

use super::transaction::{
    ChangeRange, ChangeTarget, EditProposal, FileChange, ProposalSource, TextChange,
};
use super::{Ide, IdeEvent, Notice, SemanticStatus, to_utf16};
use crate::documents::{DocumentId, Severity};
use crate::search::fuzzy_score;
use crate::tickets::{Current, RequestTicket};

/// Most completion entries shown after filtering.
pub const MAX_VISIBLE_COMPLETIONS: usize = 200;
/// Longest hover, signature or documentation text kept, in chars.
pub const MAX_DOC_CHARS: usize = 8_000;
/// Files and diagnostics per file kept for files that are not open.
pub const MAX_DIAGNOSTIC_FILES: usize = 1_000;
pub const MAX_DIAGNOSTICS_PER_FILE: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Plain,
    /// Resolve the selected completion item to show its details.
    ResolveView(usize),
    /// Resolve the item, then insert it.
    ResolveAccept(usize),
    /// Resolve the code action, then propose its edit.
    ResolveApply,
    /// Locations for an AI tool call: stored for the caller instead of
    /// navigating, and not bound to the caret.
    Tool(u64),
}

#[derive(Debug)]
struct Pending {
    ticket: RequestTicket,
    key: ServiceKey,
    purpose: Purpose,
}

/// Where the completion list was asked for, to keep using it while the
/// user types more of the same word.
#[derive(Debug)]
struct CompletionSession {
    doc: DocumentId,
    key: ServiceKey,
    /// Start of the word being completed (char offset).
    anchor: usize,
    /// Caret when the request was sent; server ranges end here.
    request_caret: usize,
    request_revision: ide_text::Revision,
    line: usize,
    /// The line's text before `anchor`, which must not change.
    line_prefix: String,
    items: Vec<CompletionItem>,
    resolved: Vec<bool>,
    is_incomplete: bool,
    loading: bool,
    /// Indexes into `items`, best first.
    filtered: Vec<usize>,
    selected: usize,
}

/// A completion entry as the UI shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionEntry {
    pub label: String,
    pub kind: Option<&'static str>,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub deprecated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionView {
    pub doc: DocumentId,
    /// Start of the completed word; the popup is placed under it.
    pub anchor: usize,
    pub entries: Vec<CompletionEntry>,
    pub selected: usize,
    pub loading: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverInfo {
    pub doc: DocumentId,
    /// The char offset the hover was asked for.
    pub offset: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureInfo {
    pub doc: DocumentId,
    pub label: String,
    /// The active parameter within `label`, in chars.
    pub active: Option<Range<usize>>,
    pub documentation: Option<String>,
    /// e.g. "1/2" when there are overloads.
    pub overloads: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocationItem {
    pub path: PathBuf,
    /// Zero-based line and UTF-16 column.
    pub position: Utf16Position,
    /// The line's text, for open documents.
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocationList {
    pub title: String,
    /// References (shown in a panel) rather than definitions (a picker).
    pub references: bool,
    pub items: Vec<LocationItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeActionItem {
    pub title: String,
    pub kind: Option<String>,
    pub preferred: bool,
    /// Why it cannot be chosen.
    pub disabled: Option<String>,
}

#[derive(Debug, Clone)]
struct CodeActionMenu {
    doc: DocumentId,
    key: ServiceKey,
    actions: Vec<CodeActionOrCommand>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameTarget {
    pub doc: DocumentId,
    pub range: Range<usize>,
    pub placeholder: String,
}

/// One problem, wherever it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub severity: Severity,
    pub message: String,
    pub source: Option<String>,
    /// Zero-based line and UTF-16 column.
    pub position: Utf16Position,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProblemFile {
    pub path: PathBuf,
    pub open: Option<DocumentId>,
    pub problems: Vec<Problem>,
}

#[derive(Debug, Default)]
struct StoredFile {
    server: String,
    version: Option<i32>,
    diagnostics: Vec<lsp_types::Diagnostic>,
}

/// The latest diagnostics a server published for each file, open or not.
/// Bounded: files beyond the limit are counted, not stored.
#[derive(Debug, Default)]
pub(crate) struct DiagnosticStore {
    files: HashMap<PathBuf, StoredFile>,
    pub(crate) dropped_files: usize,
}

impl DiagnosticStore {
    fn publish(
        &mut self,
        server: &str,
        path: PathBuf,
        version: Option<i32>,
        mut diagnostics: Vec<lsp_types::Diagnostic>,
    ) {
        if diagnostics.is_empty() {
            self.files.remove(&path);
            return;
        }
        if !self.files.contains_key(&path) && self.files.len() >= MAX_DIAGNOSTIC_FILES {
            self.dropped_files += 1;
            return;
        }
        diagnostics.truncate(MAX_DIAGNOSTICS_PER_FILE);
        self.files.insert(
            path,
            StoredFile {
                server: server.to_owned(),
                version,
                diagnostics,
            },
        );
    }

    fn clear_server(&mut self, server: &str) {
        self.files.retain(|_, f| f.server != server);
    }
}

#[derive(Debug, Default)]
pub(crate) struct SemanticState {
    pending: HashMap<SemanticOp, Pending>,
    completion: Option<CompletionSession>,
    /// Automatic completion waiting for a typing pause.
    completion_due: Option<(DocumentId, Instant, CompletionTrigger)>,
    hover: Option<HoverInfo>,
    signature: Option<SignatureInfo>,
    locations: Option<LocationList>,
    code_actions: Option<CodeActionMenu>,
    rename: Option<RenameTarget>,
    pub(crate) diagnostics: DiagnosticStore,
    /// Finished locations requests made for AI tool calls, by call.
    tool_locations: HashMap<u64, Result<Vec<LocationItem>, String>>,
}

/// Results that depend on where the caret is.
pub(crate) fn caret_bound(op: SemanticOp) -> bool {
    matches!(
        op,
        SemanticOp::Definition
            | SemanticOp::Completion
            | SemanticOp::SignatureHelp
            | SemanticOp::CodeActions
            | SemanticOp::PrepareRename
    )
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn truncate(mut text: String) -> String {
    if let Some((byte, _)) = text.char_indices().nth(MAX_DOC_CHARS) {
        text.truncate(byte);
        text.push('…');
    }
    text
}

/// Markdown or marked strings as readable plain text: code fences are
/// dropped (their content kept), emphasis and inline-code markers removed.
pub fn markdown_to_text(markdown: &str) -> String {
    let mut out = Vec::new();
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            continue;
        }
        out.push(line.replace("**", "").replace('`', ""));
    }
    truncate(out.join("\n").trim().to_owned())
}

fn documentation_text(doc: &Option<Documentation>) -> Option<String> {
    match doc.as_ref()? {
        Documentation::String(s) => Some(truncate(s.clone())),
        Documentation::MarkupContent(m) => Some(markdown_to_text(&m.value)),
    }
    .filter(|s| !s.is_empty())
}

fn hover_text(contents: HoverContents) -> String {
    let marked = |m: MarkedString| match m {
        MarkedString::String(s) => s,
        MarkedString::LanguageString(l) => l.value,
    };
    match contents {
        HoverContents::Scalar(m) => markdown_to_text(&marked(m)),
        HoverContents::Array(list) => markdown_to_text(
            &list
                .into_iter()
                .map(marked)
                .collect::<Vec<_>>()
                .join("\n\n"),
        ),
        HoverContents::Markup(m) => markdown_to_text(&m.value),
    }
}

fn kind_label(kind: Option<CompletionItemKind>) -> Option<&'static str> {
    let kind = kind?;
    Some(match kind {
        CompletionItemKind::METHOD => "method",
        CompletionItemKind::FUNCTION => "function",
        CompletionItemKind::CONSTRUCTOR => "constructor",
        CompletionItemKind::FIELD => "field",
        CompletionItemKind::VARIABLE => "variable",
        CompletionItemKind::CLASS => "class",
        CompletionItemKind::INTERFACE => "interface",
        CompletionItemKind::MODULE => "module",
        CompletionItemKind::PROPERTY => "property",
        CompletionItemKind::ENUM => "enum",
        CompletionItemKind::KEYWORD => "keyword",
        CompletionItemKind::SNIPPET => "snippet",
        CompletionItemKind::CONSTANT => "constant",
        CompletionItemKind::STRUCT => "struct",
        CompletionItemKind::ENUM_MEMBER => "variant",
        CompletionItemKind::TYPE_PARAMETER => "type parameter",
        CompletionItemKind::FILE => "file",
        CompletionItemKind::FOLDER => "folder",
        _ => "item",
    })
}

impl Ide {
    // ---- plumbing -------------------------------------------------------------

    /// The service and URI for a semantic request on `id`, or a message
    /// saying why there is none.
    fn semantic_target(&self, id: DocumentId, op: SemanticOp) -> Result<(ServiceKey, Uri), String> {
        let doc = self.documents.get(&id).ok_or("no document")?;
        let what = op.label();
        let (Some(key), Some(uri)) = (doc.service.clone(), doc.uri.clone()) else {
            return Err(match self.language_status(id).semantic {
                SemanticStatus::RestrictedWorkspace { server } => {
                    format!("{what} needs {server}, which is disabled in restricted workspaces")
                }
                SemanticStatus::NoServer => {
                    format!("No language server provides {what} for this file")
                }
                SemanticStatus::DisabledByProfile { server } => {
                    format!("{server} is disabled by the current profile")
                }
                SemanticStatus::OutsideWorkspace => "File is outside the workspace".into(),
                SemanticStatus::Service { .. } => "Language server is not available".into(),
            });
        };
        if !self.services.supports(&key, op) {
            return Err(format!("{} does not support {what}", key.server_id));
        }
        Ok((key, uri))
    }

    /// Send `request` for `id`, replacing an outstanding request of the
    /// same kind.
    fn send_semantic(
        &mut self,
        id: DocumentId,
        request: SemanticRequest,
        purpose: Purpose,
    ) -> Result<(), String> {
        let op = request.op();
        let (key, uri) = self.semantic_target(id, op)?;
        self.cancel_semantic(op);
        let doc = &self.documents[&id];
        let (revision, caret) = (doc.revision(), doc.selection.head);
        self.next_tag += 1;
        let tag = self.next_tag;
        let generation = self
            .services
            .request(&key, &uri, &request, tag)
            .map_err(|err| err.to_string())?;
        let ticket = RequestTicket {
            id: tag,
            epoch: self.permission_epoch,
            document: id,
            revision,
            generation,
            kind: op,
            caret: (caret_bound(op) && !matches!(purpose, Purpose::Tool(_))).then_some(caret),
        };
        self.semantic.pending.insert(
            op,
            Pending {
                ticket,
                key,
                purpose,
            },
        );
        Ok(())
    }

    fn cancel_semantic(&mut self, op: SemanticOp) {
        if let Some(pending) = self.semantic.pending.remove(&op) {
            self.services.cancel(&pending.key, pending.ticket.id);
            if let Purpose::Tool(call) = pending.purpose {
                self.semantic.tool_locations.insert(
                    call,
                    Err("cancelled: the request was replaced or became stale".into()),
                );
            }
        }
    }

    /// Cancel everything outstanding and close every popup (folder, trust
    /// or server changes).
    pub(crate) fn reset_semantics(&mut self) {
        let ops: Vec<SemanticOp> = self.semantic.pending.keys().copied().collect();
        for op in ops {
            self.cancel_semantic(op);
        }
        let diagnostics = std::mem::take(&mut self.semantic.diagnostics);
        let tool_locations = std::mem::take(&mut self.semantic.tool_locations);
        self.semantic = super::SemanticState {
            diagnostics,
            tool_locations,
            ..Default::default()
        };
    }

    /// A document changed or closed: requests about it are stale.
    pub(crate) fn semantics_document_changed(&mut self, id: DocumentId, closed: bool) {
        let stale: Vec<SemanticOp> = self
            .semantic
            .pending
            .iter()
            .filter(|(op, p)| {
                p.ticket.document == id
                    && !matches!(op, SemanticOp::Completion | SemanticOp::CompletionResolve)
            })
            .map(|(op, _)| *op)
            .collect();
        for op in stale {
            self.cancel_semantic(op);
        }
        if self.semantic.hover.as_ref().is_some_and(|h| h.doc == id) {
            self.semantic.hover = None;
        }
        if self
            .semantic
            .code_actions
            .as_ref()
            .is_some_and(|m| m.doc == id)
        {
            self.semantic.code_actions = None;
        }
        if self.semantic.rename.as_ref().is_some_and(|r| r.doc == id) {
            self.semantic.rename = None;
        }
        if closed {
            if self
                .semantic
                .completion
                .as_ref()
                .is_some_and(|c| c.doc == id)
            {
                self.completion_close();
            }
            if self
                .semantic
                .signature
                .as_ref()
                .is_some_and(|s| s.doc == id)
            {
                self.semantic.signature = None;
            }
        }
    }

    /// The caret moved (not by typing): caret-bound results are stale and
    /// the completion and signature popups close.
    pub(crate) fn semantics_caret_moved(&mut self, id: DocumentId) {
        let stale: Vec<SemanticOp> = self
            .semantic
            .pending
            .iter()
            .filter(|(op, p)| p.ticket.document == id && caret_bound(**op))
            .map(|(op, _)| *op)
            .collect();
        for op in stale {
            self.cancel_semantic(op);
        }
        if self
            .semantic
            .completion
            .as_ref()
            .is_some_and(|c| c.doc == id)
        {
            self.completion_close();
        }
        if self
            .semantic
            .signature
            .as_ref()
            .is_some_and(|s| s.doc == id)
        {
            self.semantic.signature = None;
        }
    }

    /// When automatic completion is due, for scheduling a wakeup.
    pub(crate) fn semantics_deadline(&self) -> Option<Instant> {
        self.semantic.completion_due.as_ref().map(|(_, at, _)| *at)
    }

    pub(crate) fn semantics_tick(&mut self, now: Instant) {
        if let Some((id, at, _)) = &self.semantic.completion_due
            && now >= *at
        {
            let id = *id;
            let (_, _, trigger) = self.semantic.completion_due.take().expect("checked");
            if let Err(err) = self.request_completion(id, trigger) {
                log::debug!("automatic completion not requested: {err}");
            }
        }
    }

    /// Store published diagnostics for the problems list (open or not).
    pub(crate) fn store_diagnostics(
        &mut self,
        key: &ServiceKey,
        uri: &Uri,
        version: Option<i32>,
        diagnostics: &[lsp_types::Diagnostic],
    ) {
        // Only from a service some open document still uses.
        if !self
            .documents
            .values()
            .any(|d| d.service.as_ref() == Some(key))
        {
            return;
        }
        let Some(path) = uri_to_path(uri) else {
            return;
        };
        if self
            .workspace
            .as_ref()
            .is_none_or(|w| !path.starts_with(w.root()))
        {
            return; // outside the folder: not this workspace's problem list
        }
        self.semantic
            .diagnostics
            .publish(&key.server_id, path, version, diagnostics.to_vec());
    }

    pub(crate) fn clear_stored_diagnostics(&mut self, server: &str) {
        self.semantic.diagnostics.clear_server(server);
    }

    // ---- typing hooks -------------------------------------------------------

    /// Called after a typing command was applied to `id`.
    pub(crate) fn semantics_typed(&mut self, id: DocumentId, typed: Option<&str>, deleted: bool) {
        let Some(doc) = self.documents.get(&id) else {
            return;
        };
        let Some(key) = doc.service.clone() else {
            return;
        };
        let triggers = self.services.trigger_characters(&key);
        let caret = doc.selection.head;
        // Signature help.
        if let Some(text) = typed {
            if text == ")"
                && self
                    .semantic
                    .signature
                    .as_ref()
                    .is_some_and(|s| s.doc == id)
            {
                self.semantic.signature = None;
                self.cancel_semantic(SemanticOp::SignatureHelp);
            } else if triggers.signature.iter().any(|t| t == text)
                || (self.semantic.signature.is_some()
                    && triggers.signature_retrigger.iter().any(|t| t == text))
            {
                let retrigger = self.semantic.signature.is_some();
                let _ = self.request_signature_help(id, Some(text.to_owned()), retrigger);
            }
        }
        // Completion.
        let active = self
            .semantic
            .completion
            .as_ref()
            .is_some_and(|c| c.doc == id);
        if active {
            if self.completion_context_valid() {
                self.completion_refilter();
                let session = self.semantic.completion.as_ref().expect("active");
                if session.is_incomplete && !session.loading && typed.is_some() {
                    self.schedule_completion(id, CompletionTrigger::Incomplete);
                }
                return;
            }
            self.completion_close();
        }
        if deleted || !self.settings.editor.auto_completion {
            return;
        }
        let Some(text) = typed else {
            return;
        };
        if triggers.completion.iter().any(|t| t == text) {
            self.semantic.completion_due = None;
            let _ = self.request_completion(id, CompletionTrigger::Character(text.to_owned()));
        } else if text.chars().all(is_word) && !text.is_empty() {
            // Only identifiers trigger automatically, after a pause.
            let _ = caret;
            self.schedule_completion(id, CompletionTrigger::Invoked);
        } else {
            self.semantic.completion_due = None;
        }
    }

    fn schedule_completion(&mut self, id: DocumentId, trigger: CompletionTrigger) {
        let delay = Duration::from_millis(self.settings.editor.completion_delay_ms.min(2_000));
        self.semantic.completion_due = Some((id, Instant::now() + delay, trigger));
    }

    /// An outstanding request of `op`, if any (tests and status).
    pub fn pending_request(&self, op: SemanticOp) -> Option<&RequestTicket> {
        self.semantic.pending.get(&op).map(|p| &p.ticket)
    }

    // ---- completion -----------------------------------------------------------

    /// Ask for completions at the caret (Ctrl+Space, or automatically).
    pub fn request_completion(
        &mut self,
        id: DocumentId,
        trigger: CompletionTrigger,
    ) -> Result<(), String> {
        self.semantic_target(id, SemanticOp::Completion)?;
        let doc = &self.documents[&id];
        let caret = doc.selection.head;
        let line = doc.text.char_to_line(caret);
        let line_start = doc.text.line_to_char(line);
        let mut anchor = caret;
        while anchor > line_start && doc.text.char_at(anchor - 1).is_some_and(is_word) {
            anchor -= 1;
        }
        let p = doc.text.char_to_utf16(caret);
        let session = CompletionSession {
            doc: id,
            key: doc.service.clone().expect("checked"),
            anchor,
            request_caret: caret,
            request_revision: doc.revision(),
            line,
            line_prefix: doc.text.slice_to_string(line_start..anchor),
            items: Vec::new(),
            resolved: Vec::new(),
            is_incomplete: false,
            loading: true,
            filtered: Vec::new(),
            selected: 0,
        };
        // Keep showing the old list while a refresh for the same word loads.
        let keep = self
            .semantic
            .completion
            .as_ref()
            .is_some_and(|c| c.doc == id && c.anchor == anchor && c.line == line);
        if keep {
            let old = self.semantic.completion.as_mut().expect("checked");
            old.request_caret = caret;
            old.request_revision = session.request_revision;
            old.loading = true;
        } else {
            self.cancel_semantic(SemanticOp::CompletionResolve);
            self.semantic.completion = Some(session);
        }
        let request = SemanticRequest::Completion {
            position: lsp_types::Position::new(p.line, p.character),
            trigger,
        };
        if let Err(err) = self.send_semantic(id, request, Purpose::Plain) {
            self.semantic.completion = None;
            return Err(err);
        }
        Ok(())
    }

    /// The completion popup's content, if it is open.
    pub fn completion(&self) -> Option<CompletionView> {
        let session = self.semantic.completion.as_ref()?;
        let entries = session
            .filtered
            .iter()
            .take(MAX_VISIBLE_COMPLETIONS)
            .map(|&i| {
                let item = &session.items[i];
                CompletionEntry {
                    label: item.label.clone(),
                    kind: kind_label(item.kind),
                    detail: item.detail.clone(),
                    documentation: documentation_text(&item.documentation),
                    deprecated: item.deprecated == Some(true)
                        || item
                            .tags
                            .as_ref()
                            .is_some_and(|t| t.contains(&lsp_types::CompletionItemTag::DEPRECATED)),
                }
            })
            .collect::<Vec<_>>();
        if entries.is_empty() && !session.loading {
            return None;
        }
        Some(CompletionView {
            doc: session.doc,
            anchor: session.anchor,
            selected: session.selected.min(entries.len().saturating_sub(1)),
            entries,
            loading: session.loading,
        })
    }

    pub fn completion_close(&mut self) {
        self.semantic.completion = None;
        self.semantic.completion_due = None;
        self.cancel_semantic(SemanticOp::Completion);
        self.cancel_semantic(SemanticOp::CompletionResolve);
    }

    /// Move the selection in the completion list (wraps around).
    pub fn completion_select(&mut self, delta: isize) {
        let Some(session) = self.semantic.completion.as_mut() else {
            return;
        };
        let len = session.filtered.len().min(MAX_VISIBLE_COMPLETIONS);
        if len == 0 {
            return;
        }
        session.selected = (session.selected as isize + delta).rem_euclid(len as isize) as usize;
        self.resolve_selected_completion();
    }

    /// Insert the selected completion. Edits are checked against the
    /// current text; stale or overlapping edits are refused, not guessed.
    pub fn completion_accept(&mut self) -> Result<(), String> {
        let Some(session) = self.semantic.completion.as_ref() else {
            return Ok(());
        };
        let Some(&index) = session.filtered.get(session.selected) else {
            return Ok(());
        };
        // Details (such as an import) may come only from resolving.
        if !session.resolved[index]
            && self
                .services
                .supports(&session.key, SemanticOp::CompletionResolve)
        {
            let item = Box::new(session.items[index].clone());
            let doc = session.doc;
            return self.send_semantic(
                doc,
                SemanticRequest::CompletionResolve(item),
                Purpose::ResolveAccept(index),
            );
        }
        self.insert_completion(index)
    }

    fn resolve_selected_completion(&mut self) {
        let Some(session) = self.semantic.completion.as_ref() else {
            return;
        };
        let Some(&index) = session.filtered.get(session.selected) else {
            return;
        };
        if session.resolved[index]
            || !self
                .services
                .supports(&session.key, SemanticOp::CompletionResolve)
        {
            return;
        }
        let item = Box::new(session.items[index].clone());
        let doc = session.doc;
        let _ = self.send_semantic(
            doc,
            SemanticRequest::CompletionResolve(item),
            Purpose::ResolveView(index),
        );
    }

    /// Is the caret still completing the word the list was asked for?
    fn completion_context_valid(&self) -> bool {
        let Some(session) = &self.semantic.completion else {
            return false;
        };
        let Some(doc) = self.documents.get(&session.doc) else {
            return false;
        };
        let caret = doc.selection.head;
        if !doc.selection.is_empty() || doc.text.char_to_line(caret) != session.line {
            return false;
        }
        let line_start = doc.text.line_to_char(session.line);
        if caret < session.anchor
            || session.anchor < line_start
            || doc.text.slice_to_string(line_start..session.anchor) != session.line_prefix
        {
            return false;
        }
        doc.text
            .slice_to_string(session.anchor..caret)
            .chars()
            .all(is_word)
    }

    fn completion_refilter(&mut self) {
        let Some(session) = self.semantic.completion.as_mut() else {
            return;
        };
        let Some(doc) = self.documents.get(&session.doc) else {
            return;
        };
        let typed = doc.text.slice_to_string(session.anchor..doc.selection.head);
        let mut scored: Vec<(i64, usize)> = session
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let key = item.filter_text.as_deref().unwrap_or(&item.label);
                if typed.is_empty() {
                    return Some((0, i));
                }
                let prefix = key.to_lowercase().starts_with(&typed.to_lowercase());
                fuzzy_score(&typed, key).map(|s| (s + if prefix { 1_000 } else { 0 }, i))
            })
            .collect();
        let items = &session.items;
        scored.sort_by(|(a, i), (b, j)| {
            let key = |k: usize| items[k].sort_text.as_deref().unwrap_or(&items[k].label);
            let pre = |k: usize| items[k].preselect != Some(true);
            b.cmp(a)
                .then_with(|| pre(*i).cmp(&pre(*j)))
                .then_with(|| key(*i).cmp(key(*j)))
        });
        let previous = session.filtered.get(session.selected).copied();
        session.filtered = scored.into_iter().map(|(_, i)| i).collect();
        session.selected = previous
            .and_then(|p| session.filtered.iter().position(|&i| i == p))
            .filter(|_| !typed.is_empty())
            .unwrap_or(0);
    }

    fn insert_completion(&mut self, index: usize) -> Result<(), String> {
        let session = self.semantic.completion.take().expect("checked by caller");
        self.semantic.completion_due = None;
        self.cancel_semantic(SemanticOp::Completion);
        self.cancel_semantic(SemanticOp::CompletionResolve);
        let doc = self
            .documents
            .get(&session.doc)
            .ok_or("the document was closed")?;
        let item = &session.items[index];
        let caret = doc.selection.head;
        let unchanged = doc.revision() == session.request_revision;
        // Convert a server position that was computed for the request
        // text. Positions are trusted on unchanged lines and before the
        // anchor on the completion line; elsewhere only if nothing changed.
        let convert = |p: lsp_types::Position, extend: bool| -> Option<usize> {
            let line = p.line as usize;
            let offset = doc.text.checked_utf16_to_char(to_utf16(p))?;
            if extend && offset == session.request_caret.min(doc.text.len_chars()) && !unchanged {
                return Some(caret);
            }
            if unchanged || line != session.line || offset <= session.anchor {
                return Some(offset);
            }
            if offset == session.request_caret {
                // The server's range ends where the caret was: extend it
                // over what was typed since.
                return Some(caret);
            }
            None
        };
        let (range, new_text) = match &item.text_edit {
            Some(CompletionTextEdit::Edit(edit)) => {
                let start = convert(edit.range.start, false);
                let end = convert(edit.range.end, true);
                match (start, end) {
                    (Some(s), Some(e))
                        if s <= e && s <= caret && e >= session.anchor.min(caret) =>
                    {
                        (s..e.max(caret), edit.new_text.clone())
                    }
                    _ => {
                        return Err(format!(
                            "`{}` has an edit outside the current text",
                            item.label
                        ));
                    }
                }
            }
            Some(CompletionTextEdit::InsertAndReplace(edit)) => {
                // Insert mode: replace what is before the caret only.
                let start = convert(edit.insert.start, false);
                let end = convert(edit.insert.end, true);
                match (start, end) {
                    (Some(s), Some(e)) if s <= e && s <= caret => {
                        (s..e.max(caret), edit.new_text.clone())
                    }
                    _ => {
                        return Err(format!(
                            "`{}` has an edit outside the current text",
                            item.label
                        ));
                    }
                }
            }
            None => (
                session.anchor..caret,
                item.insert_text
                    .clone()
                    .unwrap_or_else(|| item.label.clone()),
            ),
        };
        let (text, caret_in_text) = if item.insert_text_format == Some(InsertTextFormat::SNIPPET) {
            expand_snippet(&new_text).unwrap_or_else(|| {
                let label = item.label.clone();
                let len = label.chars().count();
                (label, len)
            })
        } else {
            let len = new_text.chars().count();
            (new_text, len)
        };
        let mut edits = vec![TextChange::chars(range.clone(), text)];
        for extra in item.additional_text_edits.iter().flatten() {
            let start = convert(extra.range.start, false);
            let end = convert(extra.range.end, false);
            match (start, end) {
                (Some(s), Some(e)) if s <= e => {
                    edits.push(TextChange::chars(s..e, extra.new_text.clone()))
                }
                _ => {
                    return Err(format!(
                        "`{}` has an additional edit that no longer fits the text",
                        item.label
                    ));
                }
            }
        }
        // Where the caret lands: inside the main edit, shifted by
        // additional edits placed before it.
        let shift: isize = edits[1..]
            .iter()
            .filter_map(|e| match &e.range {
                ChangeRange::Chars(r) if r.end <= range.start => {
                    Some(e.new_text.chars().count() as isize - r.len() as isize)
                }
                _ => None,
            })
            .sum();
        let target = (range.start as isize + shift) as usize + caret_in_text;
        let doc_id = session.doc;
        let proposal = EditProposal {
            title: format!("Complete `{}`", item.label),
            source: ProposalSource::LanguageServer(session.key.server_id.clone()),
            explanation: String::new(),
            evidence: Vec::new(),
            changes: vec![FileChange {
                target: ChangeTarget::Document {
                    id: doc_id,
                    revision: doc.revision(),
                },
                edits,
            }],
        };
        self.apply_local(&proposal)?;
        if let Some(doc) = self.documents.get_mut(&doc_id) {
            doc.selection = Selection::caret(target.min(doc.text.len_chars()));
        }
        if item.command.is_some() {
            log::debug!("completion command for `{}` not run", item.label);
        }
        Ok(())
    }

    /// Apply a single-document proposal as one undo step, outside the
    /// multi-file journal (completion, formatting).
    fn apply_local(&mut self, proposal: &EditProposal) -> Result<(), String> {
        let id = self
            .apply_proposal(proposal, &|_, _| true)
            .map_err(|conflicts| {
                conflicts
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            })?;
        self.journal.discard(id);
        Ok(())
    }

    // ---- hover and signature help --------------------------------------------

    /// Ask for hover information at a char offset (pointer rest).
    pub fn request_hover(&mut self, id: DocumentId, offset: usize) -> Result<(), String> {
        if self
            .semantic
            .hover
            .as_ref()
            .is_some_and(|h| h.doc == id && h.offset == offset)
        {
            return Ok(());
        }
        if self
            .semantic
            .pending
            .get(&SemanticOp::Hover)
            .is_some_and(|p| p.ticket.document == id && p.ticket.caret == Some(offset))
        {
            return Ok(());
        }
        let doc = self.documents.get(&id).ok_or("no document")?;
        let p = doc.text.char_to_utf16(offset.min(doc.text.len_chars()));
        self.semantic.hover = None;
        self.send_semantic(
            id,
            SemanticRequest::Hover {
                position: lsp_types::Position::new(p.line, p.character),
            },
            Purpose::Plain,
        )?;
        // Hover is bound to the pointer position, recorded in `caret`.
        if let Some(p) = self.semantic.pending.get_mut(&SemanticOp::Hover) {
            p.ticket.caret = Some(offset);
        }
        Ok(())
    }

    pub fn hover(&self) -> Option<&HoverInfo> {
        self.semantic.hover.as_ref()
    }

    pub fn clear_hover(&mut self) {
        self.semantic.hover = None;
        self.cancel_semantic(SemanticOp::Hover);
    }

    pub fn request_signature_help(
        &mut self,
        id: DocumentId,
        trigger_character: Option<String>,
        is_retrigger: bool,
    ) -> Result<(), String> {
        let doc = self.documents.get(&id).ok_or("no document")?;
        let p = doc.text.char_to_utf16(doc.selection.head);
        self.send_semantic(
            id,
            SemanticRequest::SignatureHelp {
                position: lsp_types::Position::new(p.line, p.character),
                trigger_character,
                is_retrigger,
            },
            Purpose::Plain,
        )
    }

    pub fn signature_help(&self) -> Option<&SignatureInfo> {
        self.semantic.signature.as_ref()
    }

    pub fn close_signature_help(&mut self) {
        self.semantic.signature = None;
        self.cancel_semantic(SemanticOp::SignatureHelp);
    }

    // ---- navigation -------------------------------------------------------------

    /// Request the definition of the symbol at the caret. One result
    /// navigates; several open a [`LocationList`].
    pub fn goto_definition(&mut self, id: DocumentId) -> Result<(), String> {
        let doc = self.documents.get(&id).ok_or("no document")?;
        let p = doc.text.char_to_utf16(doc.selection.head);
        self.send_semantic(
            id,
            SemanticRequest::Definition {
                position: lsp_types::Position::new(p.line, p.character),
            },
            Purpose::Plain,
        )
    }

    pub fn find_references(&mut self, id: DocumentId) -> Result<(), String> {
        let doc = self.documents.get(&id).ok_or("no document")?;
        let p = doc.text.char_to_utf16(doc.selection.head);
        self.send_semantic(
            id,
            SemanticRequest::References {
                position: lsp_types::Position::new(p.line, p.character),
                include_declaration: true,
            },
            Purpose::Plain,
        )
    }

    /// Ask the language server for the definitions (or references) of
    /// the symbol at `position` (zero-based line, UTF-16 column) for AI
    /// tool call `call`. The answer is kept for
    /// [`take_tool_locations`](Self::take_tool_locations); it never moves
    /// the caret or opens a list. A newer request of the same kind, an
    /// edit of the document or a permission change makes it an error.
    pub fn request_tool_locations(
        &mut self,
        id: DocumentId,
        position: Utf16Position,
        references: bool,
        call: u64,
    ) -> Result<(), String> {
        let position = lsp_types::Position::new(position.line, position.character);
        let request = if references {
            SemanticRequest::References {
                position,
                include_declaration: true,
            }
        } else {
            SemanticRequest::Definition { position }
        };
        self.send_semantic(id, request, Purpose::Tool(call))
    }

    /// The finished answer for AI tool call `call`, once.
    pub fn take_tool_locations(&mut self, call: u64) -> Option<Result<Vec<LocationItem>, String>> {
        self.semantic.tool_locations.remove(&call)
    }

    /// Stop waiting for AI tool call `call`.
    pub fn cancel_tool_locations(&mut self, call: u64) {
        let ops: Vec<SemanticOp> = self
            .semantic
            .pending
            .iter()
            .filter(|(_, p)| p.purpose == Purpose::Tool(call))
            .map(|(op, _)| *op)
            .collect();
        for op in ops {
            self.cancel_semantic(op);
        }
        self.semantic.tool_locations.remove(&call);
    }

    /// Definitions or references waiting to be chosen from.
    pub fn locations(&self) -> Option<&LocationList> {
        self.semantic.locations.as_ref()
    }

    pub fn close_locations(&mut self) {
        self.semantic.locations = None;
    }

    /// Go to entry `index` of the location list (which stays open).
    pub fn open_location(&mut self, index: usize) -> Vec<IdeEvent> {
        let mut events = Vec::new();
        let Some(item) = self
            .semantic
            .locations
            .as_ref()
            .and_then(|l| l.items.get(index))
            .cloned()
        else {
            return events;
        };
        self.go_to_path(&item.path, item.position, &mut events);
        events
    }

    /// Open `path` (if needed) with the caret at `position`.
    pub(crate) fn go_to_path(
        &mut self,
        path: &Path,
        position: Utf16Position,
        events: &mut Vec<IdeEvent>,
    ) {
        if let Some(target) = self
            .documents
            .values()
            .find(|d| d.path == path)
            .map(|d| d.id)
        {
            self.reveal(target, position, events);
            events.push(IdeEvent::Navigate(target));
        } else if let Err(err) = self.start_open(path, Some(position)) {
            events.push(IdeEvent::Notice(Notice::Error(err.to_string())));
        }
    }

    fn location_items(&self, locations: Vec<lsp_types::Location>) -> (Vec<LocationItem>, usize) {
        let mut skipped = 0;
        let mut items: Vec<LocationItem> = locations
            .into_iter()
            .filter_map(|l| {
                let Some(path) = uri_to_path(&l.uri) else {
                    skipped += 1;
                    return None;
                };
                let position = to_utf16(l.range.start);
                let preview = self
                    .documents
                    .values()
                    .find(|d| d.path == path)
                    .and_then(|d| {
                        d.text
                            .line(position.line as usize)
                            .map(|line| line.to_string().trim().chars().take(200).collect())
                    });
                Some(LocationItem {
                    path,
                    position,
                    preview,
                })
            })
            .collect();
        items.sort_by(|a, b| {
            (a.path.as_path(), a.position.line, a.position.character).cmp(&(
                b.path.as_path(),
                b.position.line,
                b.position.character,
            ))
        });
        items.dedup();
        (items, skipped)
    }

    // ---- formatting, rename, code actions -------------------------------------

    pub fn format_document(&mut self, id: DocumentId) -> Result<(), String> {
        let insert_spaces = self
            .documents
            .get(&id)
            .is_none_or(|d| !d.text.text().starts_with('\t'));
        self.send_semantic(
            id,
            SemanticRequest::Formatting {
                tab_size: 4,
                insert_spaces,
            },
            Purpose::Plain,
        )
    }

    /// Start renaming the symbol at the caret. With `prepareRename` the
    /// server says what can be renamed; otherwise the word at the caret is
    /// used. The target appears in [`Ide::rename_target`].
    pub fn prepare_rename(&mut self, id: DocumentId) -> Result<(), String> {
        let (key, _) = self.semantic_target(id, SemanticOp::Rename)?;
        let doc = &self.documents[&id];
        if self.services.supports(&key, SemanticOp::PrepareRename) {
            let p = doc.text.char_to_utf16(doc.selection.head);
            return self.send_semantic(
                id,
                SemanticRequest::PrepareRename {
                    position: lsp_types::Position::new(p.line, p.character),
                },
                Purpose::Plain,
            );
        }
        let range = doc.text.word_range_at(doc.selection.head);
        if range.is_empty() {
            return Err("Put the caret on a symbol to rename it".into());
        }
        self.semantic.rename = Some(RenameTarget {
            doc: id,
            placeholder: doc.text.slice_to_string(range.clone()),
            range,
        });
        Ok(())
    }

    pub fn rename_target(&self) -> Option<&RenameTarget> {
        self.semantic.rename.as_ref()
    }

    pub fn cancel_rename(&mut self) {
        self.semantic.rename = None;
        self.cancel_semantic(SemanticOp::PrepareRename);
        self.cancel_semantic(SemanticOp::Rename);
    }

    /// Ask the server to rename the prepared target; the result is proposed
    /// for review ([`IdeEvent::Review`]).
    pub fn rename(&mut self, new_name: &str) -> Result<(), String> {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            return Err("The new name is empty".into());
        }
        let target = self.semantic.rename.take().ok_or("nothing to rename")?;
        let doc = self
            .documents
            .get(&target.doc)
            .ok_or("the document was closed")?;
        let p = doc.text.char_to_utf16(target.range.start);
        self.send_semantic(
            target.doc,
            SemanticRequest::Rename {
                position: lsp_types::Position::new(p.line, p.character),
                new_name: new_name.to_owned(),
            },
            Purpose::Plain,
        )
    }

    /// Ask for code actions (quick fixes) at the selection, passing the
    /// diagnostics that overlap it.
    pub fn request_code_actions(&mut self, id: DocumentId) -> Result<(), String> {
        let doc = self.documents.get(&id).ok_or("no document")?;
        let range = doc.selection.range();
        let start = doc.text.char_to_utf16(range.start);
        let end = doc.text.char_to_utf16(range.end);
        let lsp_range = lsp_types::Range::new(
            lsp_types::Position::new(start.line, start.character),
            lsp_types::Position::new(end.line, end.character),
        );
        let overlaps = |r: &lsp_types::Range| r.start <= lsp_range.end && r.end >= lsp_range.start;
        // The server's own objects (with `code` and `data`) when they are
        // for this exact text; otherwise the live diagnostics, which have
        // followed the edits made since.
        let stored = self
            .semantic
            .diagnostics
            .files
            .get(&doc.path)
            .filter(|f| f.version.is_some_and(|v| v == doc.lsp_version()));
        let diagnostics: Vec<lsp_types::Diagnostic> = match stored {
            Some(f) => f
                .diagnostics
                .iter()
                .filter(|d| overlaps(&d.range))
                .take(50)
                .cloned()
                .collect(),
            None => doc
                .diagnostics
                .iter()
                .map(|d| {
                    let s = doc.text.char_to_utf16(d.range.start);
                    let e = doc.text.char_to_utf16(d.range.end);
                    lsp_types::Diagnostic {
                        range: lsp_types::Range::new(
                            lsp_types::Position::new(s.line, s.character),
                            lsp_types::Position::new(e.line, e.character),
                        ),
                        severity: Some(d.severity.to_lsp()),
                        source: d.source.clone(),
                        message: d.message.clone(),
                        ..Default::default()
                    }
                })
                .filter(|d| overlaps(&d.range))
                .take(50)
                .collect(),
        };
        self.send_semantic(
            id,
            SemanticRequest::CodeActions {
                range: lsp_range,
                diagnostics,
            },
            Purpose::Plain,
        )
    }

    pub fn code_actions(&self) -> Option<Vec<CodeActionItem>> {
        let menu = self.semantic.code_actions.as_ref()?;
        Some(
            menu.actions
                .iter()
                .map(|a| match a {
                    CodeActionOrCommand::Command(c) => CodeActionItem {
                        title: c.title.clone(),
                        kind: None,
                        preferred: false,
                        disabled: Some("runs a server command, which Sorite does not do".into()),
                    },
                    CodeActionOrCommand::CodeAction(a) => CodeActionItem {
                        title: a.title.clone(),
                        kind: a.kind.as_ref().map(|k| k.as_str().to_owned()),
                        preferred: a.is_preferred == Some(true),
                        disabled: a.disabled.as_ref().map(|d| d.reason.clone()).or_else(|| {
                            (a.edit.is_none() && a.command.is_some() && a.data.is_none())
                                .then(|| "runs a server command, which Sorite does not do".into())
                        }),
                    },
                })
                .collect(),
        )
    }

    pub fn close_code_actions(&mut self) {
        self.semantic.code_actions = None;
        self.cancel_semantic(SemanticOp::CodeActionResolve);
    }

    /// Choose a code action: its edit is proposed for review. Actions that
    /// only run a server command are refused.
    pub fn choose_code_action(&mut self, index: usize) -> Result<Vec<IdeEvent>, String> {
        let menu = self
            .semantic
            .code_actions
            .clone()
            .ok_or("no code actions")?;
        let action = match menu.actions.get(index).ok_or("no such action")? {
            CodeActionOrCommand::Command(c) => {
                return Err(format!(
                    "“{}” runs a server command, which Sorite does not do",
                    c.title
                ));
            }
            CodeActionOrCommand::CodeAction(a) => a.clone(),
        };
        if let Some(disabled) = &action.disabled {
            return Err(format!(
                "“{}” is unavailable: {}",
                action.title, disabled.reason
            ));
        }
        self.semantic.code_actions = None;
        if action.edit.is_none()
            && self
                .services
                .supports(&menu.key, SemanticOp::CodeActionResolve)
        {
            self.send_semantic(
                menu.doc,
                SemanticRequest::CodeActionResolve(Box::new(action)),
                Purpose::ResolveApply,
            )?;
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        self.propose_code_action(&menu.key, action, &mut events);
        Ok(events)
    }

    fn propose_code_action(
        &mut self,
        key: &ServiceKey,
        action: CodeAction,
        events: &mut Vec<IdeEvent>,
    ) {
        let Some(edit) = &action.edit else {
            events.push(IdeEvent::Notice(Notice::Warning(format!(
                "“{}” has no edit Sorite can apply",
                action.title
            ))));
            return;
        };
        match self.proposal_from_lsp(&key.server_id, &action.title, edit) {
            Ok(mut proposal) => {
                proposal.explanation = match &action.kind {
                    Some(kind) => format!("Code action ({}) from {}", kind.as_str(), key.server_id),
                    None => format!("Code action from {}", key.server_id),
                };
                proposal.evidence = action
                    .diagnostics
                    .iter()
                    .flatten()
                    .map(|d| d.message.clone())
                    .collect();
                if action.command.is_some() {
                    proposal
                        .evidence
                        .push("The server also asked to run a command; it is not run.".into());
                }
                events.push(IdeEvent::Review(Box::new(proposal)));
            }
            Err(conflict) => events.push(IdeEvent::Notice(Notice::Error(format!(
                "“{}” cannot be applied: {conflict}",
                action.title
            )))),
        }
    }

    // ---- problems ---------------------------------------------------------------

    /// Problems in the folder, grouped by file: most severe files first.
    /// Open documents use their live diagnostics (which follow edits);
    /// other files use what the server last published.
    pub fn problems(&self) -> Vec<ProblemFile> {
        let mut files: Vec<ProblemFile> = Vec::new();
        for doc in self.documents.values() {
            if doc.diagnostics.is_empty() {
                continue;
            }
            let problems = doc
                .diagnostics
                .iter()
                .map(|d| Problem {
                    severity: d.severity,
                    message: d.message.clone(),
                    source: d.source.clone(),
                    position: doc.text.char_to_utf16(d.range.start),
                })
                .collect();
            files.push(ProblemFile {
                path: doc.path.clone(),
                open: Some(doc.id),
                problems,
            });
        }
        for (path, stored) in &self.semantic.diagnostics.files {
            if self
                .documents
                .values()
                .any(|d| &d.path == path && d.service.is_some())
            {
                continue;
            }
            files.push(ProblemFile {
                path: path.clone(),
                open: None,
                problems: stored
                    .diagnostics
                    .iter()
                    .map(|d| Problem {
                        severity: Severity::from_lsp(d.severity),
                        message: d.message.clone(),
                        source: d.source.clone(),
                        position: to_utf16(d.range.start),
                    })
                    .collect(),
            });
        }
        for file in &mut files {
            file.problems.sort_by(|a, b| {
                a.severity.rank().cmp(&b.severity.rank()).then(
                    (a.position.line, a.position.character)
                        .cmp(&(b.position.line, b.position.character)),
                )
            });
        }
        files.sort_by(|a, b| {
            let worst = |f: &ProblemFile| f.problems.first().map_or(9, |p| p.severity.rank());
            worst(a).cmp(&worst(b)).then_with(|| a.path.cmp(&b.path))
        });
        files
    }

    /// Files whose diagnostics were not stored because the limit was hit.
    pub fn problems_dropped(&self) -> usize {
        self.semantic.diagnostics.dropped_files
    }

    /// Open a problem's file at its position.
    pub fn open_problem(&mut self, path: &Path, position: Utf16Position) -> Vec<IdeEvent> {
        let mut events = Vec::new();
        self.go_to_path(path, position, &mut events);
        events
    }

    // ---- answers ----------------------------------------------------------------

    pub(crate) fn finish_semantic(
        &mut self,
        tag: u64,
        op: SemanticOp,
        generation: u64,
        result: Result<SemanticResponse, String>,
        events: &mut Vec<IdeEvent>,
    ) {
        let Some(pending) = self.semantic.pending.get(&op) else {
            return; // cancelled or superseded
        };
        if pending.ticket.id != tag {
            return;
        }
        let pending = self.semantic.pending.remove(&op).expect("checked");
        let doc = self.documents.get(&pending.ticket.document);
        let current = Current {
            epoch: self.permission_epoch,
            revision: doc.map(|d| d.revision()),
            caret: if op == SemanticOp::Hover {
                pending.ticket.caret
            } else {
                doc.map(|d| d.selection.head)
            },
            generation,
        };
        // Completion lists survive typing in the same word; the session
        // checks that itself.
        let stale = match op {
            SemanticOp::Completion | SemanticOp::CompletionResolve => {
                if current.epoch != pending.ticket.epoch {
                    Some("the workspace or its permissions changed")
                } else if current.generation != pending.ticket.generation {
                    Some("the language server restarted")
                } else if !self.completion_context_valid() {
                    Some("the caret left the word")
                } else {
                    None
                }
            }
            _ => pending.ticket.stale_reason(&current),
        };
        if let Purpose::Tool(call) = pending.purpose {
            let outcome = match (stale, result) {
                (Some(reason), _) => Err(format!("stale: {reason}")),
                (None, Err(message)) => Err(message),
                (None, Ok(SemanticResponse::Locations(locations))) => {
                    Ok(self.location_items(locations).0)
                }
                (None, Ok(_)) => Err("unexpected language server answer".into()),
            };
            self.semantic.tool_locations.insert(call, outcome);
            events.push(IdeEvent::Changed);
            return;
        }
        if let Some(reason) = stale {
            log::debug!("dropped a {} result: {reason}", op.label());
            if op == SemanticOp::Completion {
                self.semantic.completion = None;
            }
            return;
        }
        let response = match result {
            Ok(response) => response,
            Err(message) => {
                if op == SemanticOp::Completion
                    && let Some(session) = &mut self.semantic.completion
                {
                    session.loading = false;
                }
                // Background queries fail quietly; user actions say why.
                if !matches!(
                    op,
                    SemanticOp::Completion
                        | SemanticOp::CompletionResolve
                        | SemanticOp::Hover
                        | SemanticOp::SignatureHelp
                ) || message != "cancelled"
                {
                    if matches!(
                        op,
                        SemanticOp::Hover
                            | SemanticOp::SignatureHelp
                            | SemanticOp::Completion
                            | SemanticOp::CompletionResolve
                    ) {
                        log::debug!("{} failed: {message}", op.label());
                    } else {
                        events.push(IdeEvent::Notice(Notice::Error(format!(
                            "{} failed: {message}",
                            capitalise(op.label())
                        ))));
                    }
                }
                events.push(IdeEvent::Changed);
                return;
            }
        };
        let id = pending.ticket.document;
        match response {
            SemanticResponse::Completion {
                items,
                is_incomplete,
            } => {
                if let Some(session) = &mut self.semantic.completion {
                    session.resolved = vec![false; items.len()];
                    session.items = items;
                    session.is_incomplete = is_incomplete;
                    session.loading = false;
                    session.selected = 0;
                    self.completion_refilter();
                    self.resolve_selected_completion();
                }
            }
            SemanticResponse::CompletionItem(item) => {
                let index = match pending.purpose {
                    Purpose::ResolveView(i) | Purpose::ResolveAccept(i) => i,
                    _ => return,
                };
                if let Some(session) = &mut self.semantic.completion
                    && index < session.items.len()
                {
                    session.items[index] = *item;
                    session.resolved[index] = true;
                }
                if matches!(pending.purpose, Purpose::ResolveAccept(_))
                    && let Err(err) = self.insert_completion(index)
                {
                    events.push(IdeEvent::Notice(Notice::Warning(err)));
                }
            }
            SemanticResponse::Hover(hover) => {
                let text = hover.map(|h| hover_text(h.contents)).unwrap_or_default();
                if !text.is_empty() {
                    self.semantic.hover = Some(HoverInfo {
                        doc: id,
                        offset: pending.ticket.caret.unwrap_or(0),
                        text,
                    });
                }
            }
            SemanticResponse::SignatureHelp(help) => {
                self.semantic.signature = help.and_then(|help| {
                    let count = help.signatures.len();
                    let active_index =
                        (help.active_signature.unwrap_or(0) as usize).min(count.saturating_sub(1));
                    let signature = help.signatures.into_iter().nth(active_index)?;
                    let active_param = signature.active_parameter.or(help.active_parameter);
                    let label = truncate(signature.label.clone());
                    let active = active_param
                        .and_then(|i| signature.parameters.as_ref()?.get(i as usize))
                        .and_then(|p| match &p.label {
                            ParameterLabel::Simple(s) => {
                                let byte = label.find(s.as_str())?;
                                let start = label[..byte].chars().count();
                                Some(start..start + s.chars().count())
                            }
                            ParameterLabel::LabelOffsets([s, e]) => {
                                // UTF-16 offsets into the label.
                                let to_char = |u: u32| {
                                    let mut units = 0u32;
                                    for (i, c) in label.chars().enumerate() {
                                        if units >= u {
                                            return Some(i);
                                        }
                                        units += c.len_utf16() as u32;
                                    }
                                    (units >= u).then(|| label.chars().count())
                                };
                                let (s, e) = (to_char(*s)?, to_char(*e)?);
                                (s <= e).then_some(s..e)
                            }
                        });
                    Some(SignatureInfo {
                        doc: id,
                        documentation: documentation_text(&signature.documentation),
                        label,
                        active,
                        overloads: (count > 1).then(|| format!("{}/{count}", active_index + 1)),
                    })
                });
            }
            SemanticResponse::Locations(locations) => {
                let (items, skipped) = self.location_items(locations);
                if skipped > 0 {
                    events.push(IdeEvent::Notice(Notice::Info(format!(
                        "{skipped} result(s) are not files and are not shown"
                    ))));
                }
                match (op, items.len()) {
                    (_, 0) => events.push(IdeEvent::Notice(Notice::Info(
                        if op == SemanticOp::Definition {
                            "No definition found"
                        } else {
                            "No references found"
                        }
                        .into(),
                    ))),
                    (SemanticOp::Definition, 1) => {
                        let item = items.into_iter().next().expect("one");
                        self.go_to_path(&item.path, item.position, events);
                    }
                    _ => {
                        self.semantic.locations = Some(LocationList {
                            references: op == SemanticOp::References,
                            title: if op == SemanticOp::Definition {
                                format!("{} definitions", items.len())
                            } else {
                                format!("{} references", items.len())
                            },
                            items,
                        });
                    }
                }
            }
            SemanticResponse::TextEdits(edits) => {
                if edits.is_empty() {
                    events.push(IdeEvent::Notice(Notice::Info("Already formatted".into())));
                } else {
                    let proposal = EditProposal {
                        title: "Format Document".into(),
                        source: ProposalSource::LanguageServer(pending.key.server_id.clone()),
                        explanation: String::new(),
                        evidence: Vec::new(),
                        changes: vec![FileChange {
                            target: ChangeTarget::Document {
                                id,
                                revision: pending.ticket.revision,
                            },
                            edits: edits
                                .into_iter()
                                .map(|e| TextChange {
                                    range: ChangeRange::Utf16(
                                        to_utf16(e.range.start),
                                        to_utf16(e.range.end),
                                    ),
                                    new_text: e.new_text,
                                    expected: None,
                                })
                                .collect(),
                        }],
                    };
                    if let Err(err) = self.apply_local(&proposal) {
                        events.push(IdeEvent::Notice(Notice::Error(format!(
                            "Formatting was not applied: {err}"
                        ))));
                    }
                }
            }
            SemanticResponse::PrepareRename(answer) => {
                let Some(doc) = self.documents.get(&id) else {
                    return;
                };
                let range = |r: lsp_types::Range| {
                    let s = doc.text.checked_utf16_to_char(to_utf16(r.start))?;
                    let e = doc.text.checked_utf16_to_char(to_utf16(r.end))?;
                    (s < e).then_some(s..e)
                };
                let target = match answer {
                    None => None,
                    Some(PrepareRenameResponse::Range(r)) => range(r).map(|r| {
                        let placeholder = doc.text.slice_to_string(r.clone());
                        (r, placeholder)
                    }),
                    Some(PrepareRenameResponse::RangeWithPlaceholder {
                        range: r,
                        placeholder,
                    }) => range(r).map(|r| (r, placeholder)),
                    Some(PrepareRenameResponse::DefaultBehavior { .. }) => {
                        let r = doc.text.word_range_at(doc.selection.head);
                        (!r.is_empty()).then(|| {
                            let placeholder = doc.text.slice_to_string(r.clone());
                            (r, placeholder)
                        })
                    }
                };
                match target {
                    Some((range, placeholder)) => {
                        self.semantic.rename = Some(RenameTarget {
                            doc: id,
                            range,
                            placeholder,
                        });
                    }
                    None => events.push(IdeEvent::Notice(Notice::Info(
                        "This symbol cannot be renamed".into(),
                    ))),
                }
            }
            SemanticResponse::WorkspaceEdit(edit) => {
                let Some(edit) = edit else {
                    events.push(IdeEvent::Notice(Notice::Info("Nothing to rename".into())));
                    return;
                };
                match self.proposal_from_lsp(&pending.key.server_id, "Rename symbol", &edit) {
                    Ok(mut proposal) => {
                        proposal.explanation =
                            format!("Rename proposed by {}", pending.key.server_id);
                        events.push(IdeEvent::Review(Box::new(proposal)));
                    }
                    Err(conflict) => events.push(IdeEvent::Notice(Notice::Error(format!(
                        "The rename cannot be applied: {conflict}"
                    )))),
                }
            }
            SemanticResponse::CodeActions(actions) => {
                if actions.is_empty() {
                    events.push(IdeEvent::Notice(Notice::Info(
                        "No code actions here".into(),
                    )));
                } else {
                    self.semantic.code_actions = Some(CodeActionMenu {
                        doc: id,
                        key: pending.key.clone(),
                        actions,
                    });
                }
            }
            SemanticResponse::CodeAction(action) => {
                self.semantic.code_actions = None;
                self.propose_code_action(&pending.key, *action, events);
            }
        }
        events.push(IdeEvent::Changed);
    }
}

fn capitalise(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
