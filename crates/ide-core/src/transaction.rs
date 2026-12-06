//! Multi-file edit proposals applied as checked transactions.
//!
//! Every non-typing change to text (a language server's workspace edit, an
//! AI suggestion, replace-all) goes through this engine:
//!
//! 1. **Preflight** resolves every target and checks it without changing
//!    anything: paths stay inside the open folder and are regular files
//!    (no links, folders or devices), documents are at the expected
//!    revision, ranges are valid and do not overlap.
//! 2. **Apply** changes editor buffers only, one undo step per document,
//!    edits in descending order so earlier offsets stay valid. Files that
//!    were not open are opened; new files become unsaved buffers that are
//!    created on disk only by an explicit save (which never overwrites).
//!    Nothing is saved automatically.
//! 3. The **journal** can undo the whole transaction across documents, but
//!    only if none of them changed since; otherwise it refuses and changes
//!    nothing.
//!
//! Disk changes are per file (see [`Ide::save_transaction`]); there is no
//! promise of atomicity across files.

use std::ops::Range;
use std::path::{Path, PathBuf};

use ide_text::{Edit, EditGroupHint, Revision, Selection, Utf16Position};

use ide_languages::lsp::lsp_types;
use ide_languages::lsp::uri_to_path;

use super::Ide;
use crate::documents::{DocumentId, Fingerprint, SaveError, read_document};

/// Journal entries kept for multi-file undo.
const MAX_JOURNAL: usize = 32;

/// Files one proposal may touch.
pub const MAX_PROPOSAL_FILES: usize = 1_000;
/// Edits in one proposal, all files together.
pub const MAX_PROPOSAL_EDITS: usize = 50_000;
/// Inserted text in one proposal, all edits together.
pub const MAX_PROPOSAL_TEXT_BYTES: usize = 16 * 1024 * 1024;
/// Closed files read from disk to plan one proposal, all together.
pub const MAX_PROPOSAL_LOADED_BYTES: usize = 64 * 1024 * 1024;

/// Who proposed a change, shown in the review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalSource {
    User,
    LanguageServer(String),
    Ai(String),
}

/// A set of changes to review and apply together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditProposal {
    pub title: String,
    pub source: ProposalSource,
    /// Why the change is proposed.
    pub explanation: String,
    /// Supporting facts (diagnostics, references), shown as given.
    pub evidence: Vec<String>,
    pub changes: Vec<FileChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub target: ChangeTarget,
    pub edits: Vec<TextChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeTarget {
    /// An open document at a known revision.
    Document { id: DocumentId, revision: Revision },
    /// A file by path. If it is open, its buffer is edited (and must have
    /// no unsaved changes when `version` is given); otherwise it is opened.
    File {
        path: PathBuf,
        /// The disk version the ranges were computed against, if known.
        version: Option<Fingerprint>,
    },
    /// A file that must not exist yet. Its edits are inserts at 0.
    NewFile { path: PathBuf },
}

impl ChangeTarget {
    fn label(&self, ide: &Ide) -> String {
        match self {
            ChangeTarget::Document { id, .. } => ide
                .document(*id)
                .map_or_else(|| format!("document {}", id.0), |d| d.file_name()),
            ChangeTarget::File { path, .. } | ChangeTarget::NewFile { path } => {
                path.display().to_string()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeRange {
    /// Char offsets (Unicode scalar values).
    Chars(Range<usize>),
    /// LSP positions (UTF-16 code units).
    Utf16(Utf16Position, Utf16Position),
    /// A zero-based line and char columns within it (search results).
    LineColumns { line: usize, columns: Range<usize> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextChange {
    pub range: ChangeRange,
    pub new_text: String,
    /// The text the proposer expects to replace. When given it must match;
    /// it also lets a change survive unrelated edits elsewhere (rebase).
    pub expected: Option<String>,
}

impl TextChange {
    pub fn chars(range: Range<usize>, new_text: impl Into<String>) -> Self {
        Self {
            range: ChangeRange::Chars(range),
            new_text: new_text.into(),
            expected: None,
        }
    }

    pub fn expecting(mut self, text: impl Into<String>) -> Self {
        self.expected = Some(text.into());
        self
    }
}

/// Why a proposal (or part of it) cannot be applied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Conflict {
    #[error("{0}: no folder is open")]
    NoWorkspace(String),
    #[error("{0} is outside the open folder")]
    OutsideWorkspace(String),
    #[error("{target} is not a regular file ({kind})")]
    NotRegular { target: String, kind: String },
    #[error("{0} is already open or listed twice in this change")]
    Duplicate(String),
    #[error("{0} is not open")]
    Closed(String),
    #[error("{0} changed since the proposal was made")]
    Stale(String),
    #[error("{0} has unsaved changes the proposal did not see")]
    Unsaved(String),
    #[error("{0} already exists")]
    Exists(String),
    #[error("{target}: invalid range {start}..{end} (length {len})")]
    InvalidRange {
        target: String,
        start: usize,
        end: usize,
        len: usize,
    },
    #[error("{0}: changes overlap")]
    Overlap(String),
    #[error("{target}: expected text not found at {start}..{end}")]
    Mismatch {
        target: String,
        start: usize,
        end: usize,
    },
    #[error("{0}: a new file can only receive inserted text")]
    NewFileEdit(String),
    #[error("{target}: {message}")]
    Unreadable { target: String, message: String },
    #[error("{0}")]
    TooLarge(String),
}

/// Which edits of a proposal the user accepted: `(change, edit)` indices.
pub type Accepted<'a> = &'a dyn Fn(usize, usize) -> bool;

/// One applied transaction, for multi-file undo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionRecord {
    pub id: TransactionId,
    pub title: String,
    /// Each document touched and its revision right after the change.
    pub documents: Vec<(DocumentId, Revision)>,
    /// Documents the transaction opened or created (closed again on undo
    /// if they have no other changes).
    pub opened: Vec<DocumentId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransactionId(pub u64);

#[derive(Debug, Default)]
pub(crate) struct Journal {
    records: Vec<TransactionRecord>,
    next: u64,
}

/// A target after preflight.
#[derive(Debug)]
enum Resolved {
    Open(DocumentId),
    Load {
        path: PathBuf,
        text: ide_text::Document,
        fingerprint: Fingerprint,
    },
    New(PathBuf),
}

#[derive(Debug)]
struct PlannedChange {
    resolved: Resolved,
    /// Char ranges, sorted, non-overlapping.
    edits: Vec<(Range<usize>, String)>,
    /// For each entry of `edits`: its index in the proposal's change.
    indices: Vec<usize>,
    change: usize,
}

/// What one file of a proposal would look like, for review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePreview {
    /// Index of the change in the proposal.
    pub change: usize,
    pub path: PathBuf,
    pub is_new: bool,
    pub edits: Vec<EditPreview>,
    /// The text this preview was computed from. [`Ide::apply_reviewed`]
    /// refuses to apply to anything else.
    pub basis: Basis,
}

/// The version of a target a preview showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// An open document at this revision.
    Document(DocumentId, Revision),
    /// A closed file with this content.
    Disk(Fingerprint),
    /// A file to be created.
    New,
}

impl Basis {
    fn matches(&self, other: &Basis) -> bool {
        match (self, other) {
            (Basis::Disk(a), Basis::Disk(b)) => a.same_content(b),
            _ => self == other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditPreview {
    /// Index of the edit within its change.
    pub edit: usize,
    /// Zero-based first line of the edit.
    pub line: usize,
    /// The whole lines touched, before and after.
    pub before: String,
    pub after: String,
}

/// Result of saving every document of a transaction.
#[derive(Debug, Default)]
pub struct SaveReport {
    pub saved: Vec<DocumentId>,
    /// Documents that could not be saved; their buffers keep the changes.
    pub failed: Vec<(DocumentId, SaveError)>,
}

impl Ide {
    /// Check a proposal without changing anything.
    pub fn preflight(&self, proposal: &EditProposal) -> Result<(), Vec<Conflict>> {
        self.plan(proposal, &|_, _| true).map(|_| ())
    }

    /// Apply the accepted edits of `proposal`. Everything is checked again
    /// first; on any conflict nothing changes.
    pub fn apply_proposal(
        &mut self,
        proposal: &EditProposal,
        accepted: Accepted<'_>,
    ) -> Result<TransactionId, Vec<Conflict>> {
        let plan = self.plan(proposal, accepted)?;
        Ok(self.apply_plan(proposal, plan))
    }

    /// Apply the accepted edits of a proposal the user reviewed as
    /// `reviewed` (from [`Ide::preview_proposal`]). Besides every check of
    /// [`Ide::apply_proposal`], each file must still be exactly what its
    /// preview showed: the same document revision, or the same content on
    /// disk for a closed file, so a change on disk or in the editor during
    /// the review cannot be edited blindly. On any conflict nothing changes.
    pub fn apply_reviewed(
        &mut self,
        proposal: &EditProposal,
        accepted: Accepted<'_>,
        reviewed: &[FilePreview],
    ) -> Result<TransactionId, Vec<Conflict>> {
        let plan = self.plan(proposal, accepted)?;
        let conflicts: Vec<Conflict> = plan
            .iter()
            .filter(|change| {
                let now = self.basis(&change.resolved);
                !reviewed
                    .iter()
                    .any(|p| p.change == change.change && p.basis.matches(&now))
            })
            .map(|change| Conflict::Stale(proposal.changes[change.change].target.label(self)))
            .collect();
        if !conflicts.is_empty() {
            return Err(conflicts);
        }
        Ok(self.apply_plan(proposal, plan))
    }

    fn basis(&self, resolved: &Resolved) -> Basis {
        match resolved {
            Resolved::Open(id) => Basis::Document(
                *id,
                self.documents
                    .get(id)
                    .map_or(Revision(u64::MAX), |d| d.revision()),
            ),
            Resolved::Load { fingerprint, .. } => Basis::Disk(*fingerprint),
            Resolved::New(_) => Basis::New,
        }
    }

    fn apply_plan(&mut self, proposal: &EditProposal, plan: Vec<PlannedChange>) -> TransactionId {
        // From here on nothing can fail: every check is done.
        let mut documents = Vec::new();
        let mut opened = Vec::new();
        for change in plan {
            let id = match change.resolved {
                Resolved::Open(id) => id,
                Resolved::Load {
                    path,
                    text,
                    fingerprint,
                } => {
                    let id = self.insert_document(path, text, Some(fingerprint));
                    opened.push(id);
                    id
                }
                Resolved::New(path) => {
                    let id = self.insert_new_file(path);
                    opened.push(id);
                    id
                }
            };
            if change.edits.is_empty() {
                continue;
            }
            let doc = self.documents.get_mut(&id).expect("resolved above");
            let before = doc.selection;
            let after = map_selection(before, &change.edits);
            // Descending order: each range is still valid when applied.
            let edits: Vec<Edit> = change
                .edits
                .into_iter()
                .rev()
                .map(|(range, text)| Edit::replace(range, text))
                .collect();
            doc.text.break_undo_group();
            let applied = doc
                .text
                .apply(edits, before, after, EditGroupHint::Standalone)
                .expect("ranges were checked in preflight");
            doc.text.break_undo_group();
            doc.selection = after.clamped(doc.text.len_chars());
            doc.preferred_column = None;
            documents.push((id, doc.revision()));
            self.after_changes(id, &applied);
        }
        self.journal.next += 1;
        let id = TransactionId(self.journal.next);
        self.journal.records.push(TransactionRecord {
            id,
            title: proposal.title.clone(),
            documents,
            opened,
        });
        if self.journal.records.len() > MAX_JOURNAL {
            self.journal.records.remove(0);
        }
        id
    }

    /// Transactions that can still be undone, newest last.
    pub fn transactions(&self) -> &[TransactionRecord] {
        &self.journal.records
    }

    /// Undo a whole transaction in every document it touched. Refuses, and
    /// changes nothing, if any of them was edited (or undone) since.
    pub fn undo_transaction(&mut self, id: TransactionId) -> Result<(), Vec<Conflict>> {
        let Some(index) = self.journal.records.iter().position(|r| r.id == id) else {
            return Err(vec![Conflict::Stale(format!("transaction {}", id.0))]);
        };
        let record = &self.journal.records[index];
        let conflicts: Vec<Conflict> = record
            .documents
            .iter()
            .filter_map(|(doc, revision)| match self.documents.get(doc) {
                None => Some(Conflict::Closed(format!("document {}", doc.0))),
                Some(d) if d.revision() != *revision || !d.text.can_undo() => {
                    Some(Conflict::Stale(d.file_name()))
                }
                Some(_) => None,
            })
            .collect();
        if !conflicts.is_empty() {
            return Err(conflicts);
        }
        let record = self.journal.records.remove(index);
        for (doc, _) in &record.documents {
            self.undo(*doc);
        }
        for doc in record.opened {
            if self.documents.get(&doc).is_some_and(|d| !d.is_dirty()) {
                let _ = self.close_document(doc, false);
            }
        }
        Ok(())
    }

    /// Save every document a transaction touched, one file at a time. A
    /// failure leaves that buffer unsaved and is reported; files already
    /// written stay written (there is no cross-file atomicity).
    pub fn save_transaction(&mut self, id: TransactionId) -> SaveReport {
        let mut report = SaveReport::default();
        let Some(record) = self.journal.records.iter().find(|r| r.id == id).cloned() else {
            return report;
        };
        for (doc, _) in record.documents {
            if !self.documents.contains_key(&doc) {
                continue;
            }
            match self.save(doc) {
                Ok(()) => report.saved.push(doc),
                Err(err) => report.failed.push((doc, err)),
            }
        }
        report
    }

    /// The files and lines a proposal changes, before and after, for
    /// review. Fails like [`Ide::preflight`].
    pub fn preview_proposal(
        &self,
        proposal: &EditProposal,
    ) -> Result<Vec<FilePreview>, Vec<Conflict>> {
        let plan = self.plan(proposal, &|_, _| true)?;
        Ok(plan
            .iter()
            .map(|change| {
                let (path, text, is_new) = match &change.resolved {
                    Resolved::Open(id) => {
                        let doc = &self.documents[id];
                        (doc.path.clone(), &doc.text, false)
                    }
                    Resolved::Load { path, text, .. } => (path.clone(), text, false),
                    Resolved::New(path) => (path.clone(), &*EMPTY, true),
                };
                let edits = change
                    .edits
                    .iter()
                    .zip(&change.indices)
                    .map(|((range, new_text), index)| preview_edit(text, range, new_text, *index))
                    .collect();
                FilePreview {
                    change: change.change,
                    path,
                    is_new,
                    edits,
                    basis: self.basis(&change.resolved),
                }
            })
            .collect())
    }

    fn plan(
        &self,
        proposal: &EditProposal,
        accepted: Accepted<'_>,
    ) -> Result<Vec<PlannedChange>, Vec<Conflict>> {
        // Size limits first, before anything is read or converted.
        let edits: usize = proposal.changes.iter().map(|c| c.edits.len()).sum();
        let text: usize = proposal
            .changes
            .iter()
            .flat_map(|c| &c.edits)
            .map(|e| e.new_text.len())
            .sum();
        if proposal.changes.len() > MAX_PROPOSAL_FILES
            || edits > MAX_PROPOSAL_EDITS
            || text > MAX_PROPOSAL_TEXT_BYTES
        {
            return Err(vec![Conflict::TooLarge(format!(
                "the change is too large to review ({} files, {edits} edits, {} KiB of new text; at most {MAX_PROPOSAL_FILES} files, {MAX_PROPOSAL_EDITS} edits and {} MiB)",
                proposal.changes.len(),
                text / 1024,
                MAX_PROPOSAL_TEXT_BYTES / (1024 * 1024)
            ))]);
        }
        let mut loaded = 0usize;
        let mut conflicts = Vec::new();
        let mut plan = Vec::new();
        let mut seen_docs = Vec::new();
        let mut seen_new = Vec::new();
        for (change_index, change) in proposal.changes.iter().enumerate() {
            let chosen: Vec<(usize, &TextChange)> = change
                .edits
                .iter()
                .enumerate()
                .filter(|(i, _)| accepted(change_index, *i))
                .collect();
            let edits: Vec<&TextChange> = chosen.iter().map(|(_, e)| *e).collect();
            let is_new = matches!(change.target, ChangeTarget::NewFile { .. });
            if edits.is_empty() && !is_new {
                continue;
            }
            let label = change.target.label(self);
            match self.plan_change(&change.target, &edits, &label) {
                Ok(planned)
                    if matches!(&planned.resolved, Resolved::Load { text, .. } if {
                        loaded += text.len_bytes();
                        loaded > MAX_PROPOSAL_LOADED_BYTES
                    }) =>
                {
                    return Err(vec![Conflict::TooLarge(format!(
                        "the change touches more than {} MiB of closed files",
                        MAX_PROPOSAL_LOADED_BYTES / (1024 * 1024)
                    ))]);
                }
                Ok(mut planned) => {
                    planned.indices = planned.indices.iter().map(|i| chosen[*i].0).collect();
                    planned.change = change_index;
                    let duplicate = match &planned.resolved {
                        Resolved::Open(id) => {
                            let dup = seen_docs.contains(id);
                            seen_docs.push(*id);
                            dup
                        }
                        Resolved::Load { path, .. } | Resolved::New(path) => {
                            let dup = seen_new.contains(path);
                            seen_new.push(path.clone());
                            dup
                        }
                    };
                    if duplicate {
                        conflicts.push(Conflict::Duplicate(label));
                    } else {
                        plan.push(planned);
                    }
                }
                Err(conflict) => conflicts.push(conflict),
            }
        }
        if conflicts.is_empty() {
            Ok(plan)
        } else {
            Err(conflicts)
        }
    }

    fn plan_change(
        &self,
        target: &ChangeTarget,
        edits: &[&TextChange],
        label: &str,
    ) -> Result<PlannedChange, Conflict> {
        match target {
            ChangeTarget::Document { id, revision } => {
                let doc = self
                    .documents
                    .get(id)
                    .ok_or_else(|| Conflict::Closed(label.to_owned()))?;
                let rebase = doc.revision() != *revision;
                if rebase && edits.iter().any(|e| e.expected.is_none()) {
                    return Err(Conflict::Stale(label.to_owned()));
                }
                let (ranges, indices) = resolve_edits(&doc.text, edits, label, rebase)?;
                Ok(PlannedChange {
                    resolved: Resolved::Open(*id),
                    edits: ranges,
                    indices,
                    change: 0,
                })
            }
            ChangeTarget::File { path, version } => {
                let canonical = self.resolve_in_workspace(path, label, false)?;
                if let Some(doc) = self.documents.values().find(|d| d.path == canonical) {
                    if version.is_some() && doc.is_dirty() {
                        return Err(Conflict::Unsaved(label.to_owned()));
                    }
                    if let (Some(expected), Some(known)) = (version, doc.fingerprint)
                        && !expected.same_content(&known)
                    {
                        return Err(Conflict::Stale(label.to_owned()));
                    }
                    let (ranges, indices) = resolve_edits(&doc.text, edits, label, false)?;
                    return Ok(PlannedChange {
                        resolved: Resolved::Open(doc.id),
                        edits: ranges,
                        indices,
                        change: 0,
                    });
                }
                let (text, fingerprint) = read_document(&canonical, self.max_document_bytes)
                    .map_err(|err| Conflict::Unreadable {
                        target: label.to_owned(),
                        message: err.to_string(),
                    })?;
                if version.is_some_and(|v| !v.same_content(&fingerprint)) {
                    return Err(Conflict::Stale(label.to_owned()));
                }
                let (ranges, indices) = resolve_edits(&text, edits, label, false)?;
                Ok(PlannedChange {
                    resolved: Resolved::Load {
                        path: canonical,
                        text,
                        fingerprint,
                    },
                    edits: ranges,
                    indices,
                    change: 0,
                })
            }
            ChangeTarget::NewFile { path } => {
                let canonical = self.resolve_in_workspace(path, label, true)?;
                if self.documents.values().any(|d| d.path == canonical) {
                    return Err(Conflict::Duplicate(label.to_owned()));
                }
                let empty = ide_text::Document::new();
                let (ranges, indices) = resolve_edits(&empty, edits, label, false)?;
                if ranges.iter().any(|(r, _)| !r.is_empty()) {
                    return Err(Conflict::NewFileEdit(label.to_owned()));
                }
                Ok(PlannedChange {
                    resolved: Resolved::New(canonical),
                    edits: ranges,
                    indices,
                    change: 0,
                })
            }
        }
    }

    /// Canonical path of `path` if it is inside the open folder: the parent
    /// must exist, the final component must be a plain name, and the target
    /// must be a regular file (`must_be_missing` for new files).
    pub(crate) fn resolve_in_workspace(
        &self,
        path: &Path,
        label: &str,
        must_be_missing: bool,
    ) -> Result<PathBuf, Conflict> {
        let workspace = self
            .workspace
            .as_ref()
            .ok_or_else(|| Conflict::NoWorkspace(label.to_owned()))?;
        let outside = || Conflict::OutsideWorkspace(label.to_owned());
        if !path.is_absolute() {
            return Err(outside());
        }
        let name = match path.components().next_back() {
            Some(std::path::Component::Normal(name)) => name,
            _ => return Err(outside()),
        };
        let parent = path.parent().ok_or_else(outside)?;
        let parent = crate::workspace::canonicalize(parent).map_err(|_| outside())?;
        if !parent.starts_with(workspace.root()) {
            return Err(outside());
        }
        let resolved = parent.join(name);
        match std::fs::symlink_metadata(&resolved) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if must_be_missing {
                    Ok(resolved)
                } else {
                    Err(Conflict::Unreadable {
                        target: label.to_owned(),
                        message: "file not found".into(),
                    })
                }
            }
            Err(err) => Err(Conflict::Unreadable {
                target: label.to_owned(),
                message: crate::fsio::describe(&err),
            }),
            Ok(_) if must_be_missing => Err(Conflict::Exists(label.to_owned())),
            Ok(meta) if meta.file_type().is_symlink() => Err(Conflict::NotRegular {
                target: label.to_owned(),
                kind: "symbolic link".into(),
            }),
            Ok(meta) if !meta.is_file() => Err(Conflict::NotRegular {
                target: label.to_owned(),
                kind: if meta.is_dir() {
                    "folder"
                } else {
                    "special file"
                }
                .into(),
            }),
            Ok(_) => Ok(resolved),
        }
    }
}

impl Ide {
    /// Turn a language server's `WorkspaceEdit` into a proposal for review.
    /// Versioned edits must match the version the server was sent; file
    /// renames and deletions are not supported and are refused.
    pub fn proposal_from_lsp(
        &self,
        server: &str,
        title: &str,
        edit: &lsp_types::WorkspaceEdit,
    ) -> Result<EditProposal, Conflict> {
        use lsp_types::{DocumentChangeOperation, DocumentChanges, OneOf, ResourceOp};
        let mut changes = Vec::new();
        let convert = |edit: &lsp_types::TextEdit| TextChange {
            range: ChangeRange::Utf16(
                super::to_utf16(edit.range.start),
                super::to_utf16(edit.range.end),
            ),
            new_text: edit.new_text.clone(),
            expected: None,
        };
        let target_for = |uri: &lsp_types::Uri, version: Option<i32>| {
            let path = uri_to_path(uri)
                .ok_or_else(|| Conflict::OutsideWorkspace(uri.as_str().to_owned()))?;
            let open = self.documents.values().find(|d| d.path == path);
            match (open, version) {
                (Some(doc), Some(v)) if doc.service.is_some() && doc.lsp_version() == v => {
                    Ok(ChangeTarget::Document {
                        id: doc.id,
                        revision: doc.revision(),
                    })
                }
                (Some(doc), Some(_)) => Err(Conflict::Stale(doc.file_name())),
                (Some(doc), None) => Ok(ChangeTarget::Document {
                    id: doc.id,
                    revision: doc.revision(),
                }),
                (None, _) => Ok(ChangeTarget::File {
                    path,
                    version: None,
                }),
            }
        };
        if let Some(map) = &edit.changes {
            // Deterministic order for review.
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
            for (uri, edits) in entries {
                changes.push(FileChange {
                    target: target_for(uri, None)?,
                    edits: edits.iter().map(convert).collect(),
                });
            }
        }
        let document_edit = |e: &lsp_types::TextDocumentEdit| -> Result<FileChange, Conflict> {
            Ok(FileChange {
                target: target_for(&e.text_document.uri, e.text_document.version)?,
                edits: e
                    .edits
                    .iter()
                    .map(|edit| match edit {
                        OneOf::Left(edit) => convert(edit),
                        OneOf::Right(annotated) => convert(&annotated.text_edit),
                    })
                    .collect(),
            })
        };
        match &edit.document_changes {
            None => {}
            Some(DocumentChanges::Edits(edits)) => {
                for e in edits {
                    changes.push(document_edit(e)?);
                }
            }
            Some(DocumentChanges::Operations(ops)) => {
                for op in ops {
                    match op {
                        DocumentChangeOperation::Edit(e) => changes.push(document_edit(e)?),
                        DocumentChangeOperation::Op(ResourceOp::Create(create)) => {
                            let path = uri_to_path(&create.uri).ok_or_else(|| {
                                Conflict::OutsideWorkspace(create.uri.as_str().to_owned())
                            })?;
                            changes.push(FileChange {
                                target: ChangeTarget::NewFile { path },
                                edits: Vec::new(),
                            });
                        }
                        DocumentChangeOperation::Op(op) => {
                            let kind = match op {
                                ResourceOp::Rename(_) => "renaming files",
                                _ => "deleting files",
                            };
                            return Err(Conflict::Unreadable {
                                target: title.to_owned(),
                                message: format!(
                                    "{kind} through a language server is not supported"
                                ),
                            });
                        }
                    }
                }
            }
        }
        // Edits to a file created earlier in the same edit go to that file.
        let mut merged: Vec<FileChange> = Vec::new();
        for change in changes {
            let same = |c: &FileChange| match (&c.target, &change.target) {
                (ChangeTarget::NewFile { path: a }, ChangeTarget::File { path: b, .. }) => a == b,
                _ => false,
            };
            if let Some(existing) = merged.iter_mut().find(|c| same(c)) {
                existing.edits.extend(change.edits);
            } else {
                merged.push(change);
            }
        }
        Ok(EditProposal {
            title: title.to_owned(),
            source: ProposalSource::LanguageServer(server.to_owned()),
            explanation: String::new(),
            evidence: Vec::new(),
            changes: merged,
        })
    }
}

impl Journal {
    /// Drop the record of `id` (a single-document change applied outside
    /// the multi-file journal, such as a completion).
    pub(crate) fn discard(&mut self, id: TransactionId) {
        self.records.retain(|r| r.id != id);
    }

    pub(crate) fn forget(&mut self, doc: DocumentId) {
        self.records
            .retain(|r| !r.documents.iter().any(|(d, _)| *d == doc));
    }
}

/// A document's edits in char ranges, plus the original index of each.
type ResolvedEdits = (Vec<(Range<usize>, String)>, Vec<usize>);

/// Convert, validate, sort and check a document's edits.
fn resolve_edits(
    text: &ide_text::Document,
    edits: &[&TextChange],
    label: &str,
    rebase: bool,
) -> Result<ResolvedEdits, Conflict> {
    let len = text.len_chars();
    let mut ranges = Vec::with_capacity(edits.len());
    for (index, edit) in edits.iter().enumerate() {
        let range = match &edit.range {
            ChangeRange::Chars(r) => r.clone(),
            ChangeRange::LineColumns { line, columns } => {
                let invalid = || Conflict::InvalidRange {
                    target: label.to_owned(),
                    start: columns.start,
                    end: columns.end,
                    len,
                };
                if *line >= text.len_lines() || columns.end > text.line_len_chars(*line) {
                    return Err(invalid());
                }
                let start = text.line_to_char(*line);
                start + columns.start..start + columns.end
            }
            ChangeRange::Utf16(start, end) => {
                let convert = |p: &Utf16Position| text.checked_utf16_to_char(*p);
                match (convert(start), convert(end)) {
                    (Some(s), Some(e)) => s..e,
                    _ => {
                        return Err(Conflict::InvalidRange {
                            target: label.to_owned(),
                            start: start.line as usize,
                            end: end.line as usize,
                            len,
                        });
                    }
                }
            }
        };
        if range.start > range.end || range.end > len {
            return Err(Conflict::InvalidRange {
                target: label.to_owned(),
                start: range.start,
                end: range.end,
                len,
            });
        }
        if let Some(expected) = &edit.expected
            && text.slice_to_string(range.clone()) != *expected
        {
            return Err(if rebase {
                Conflict::Stale(label.to_owned())
            } else {
                Conflict::Mismatch {
                    target: label.to_owned(),
                    start: range.start,
                    end: range.end,
                }
            });
        }
        ranges.push((range, edit.new_text.clone(), index));
    }
    ranges.sort_by_key(|(r, _, _)| (r.start, r.end));
    for pair in ranges.windows(2) {
        let (a, b) = (&pair[0].0, &pair[1].0);
        // Two inserts at one point have no defined order.
        if a.end > b.start || (a.is_empty() && b.is_empty() && a.start == b.start) {
            return Err(Conflict::Overlap(label.to_owned()));
        }
    }
    Ok(ranges.into_iter().map(|(r, t, i)| ((r, t), i)).unzip())
}

static EMPTY: std::sync::LazyLock<ide_text::Document> =
    std::sync::LazyLock::new(ide_text::Document::new);

/// The lines an edit touches, before and after it.
fn preview_edit(
    text: &ide_text::Document,
    range: &Range<usize>,
    new_text: &str,
    edit: usize,
) -> EditPreview {
    let first = text.char_to_line(range.start);
    let last = text.char_to_line(range.end);
    let start = text.line_to_char(first);
    let end = text.line_to_char(last) + text.line_len_chars(last);
    let before = text.slice_to_string(start..end);
    let after = format!(
        "{}{}{}",
        text.slice_to_string(start..range.start),
        new_text,
        text.slice_to_string(range.end..end)
    );
    EditPreview {
        edit,
        line: first,
        before,
        after,
    }
}

/// Where a selection ends up after sorted, non-overlapping edits.
fn map_selection(selection: Selection, edits: &[(Range<usize>, String)]) -> Selection {
    let map = |offset: usize| {
        let mut delta: isize = 0;
        for (range, text) in edits {
            if range.end <= offset {
                delta += text.chars().count() as isize - range.len() as isize;
            } else if range.start < offset {
                // Inside a replaced range: move to the end of its new text.
                return (range.start as isize + delta) as usize + text.chars().count();
            } else {
                break;
            }
        }
        (offset as isize + delta) as usize
    };
    Selection::new(map(selection.anchor), map(selection.head))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selections_follow_edits_before_them() {
        let edits = vec![(0..1, "abc".to_owned()), (5..7, String::new())];
        assert_eq!(
            map_selection(Selection::caret(4), &edits),
            Selection::caret(6)
        );
        assert_eq!(
            map_selection(Selection::caret(9), &edits),
            Selection::caret(9)
        );
        assert_eq!(
            map_selection(Selection::caret(6), &edits),
            Selection::caret(7),
            "inside a deleted range: its start"
        );
    }
}
