//! Open documents and their relationship to files on disk.
//!
//! Safety rules (implemented in [`crate::fsio`]):
//! - A save never overwrites a file whose content changed on disk since it
//!   was loaded or last saved, unless the user acknowledged that exact
//!   external version.
//! - Saves are atomic and go to the resolved path pinned at open time; a
//!   target or folder that later became a symbolic link is refused.
//! - External changes to a clean document reload it; external changes to a
//!   dirty document are reported and never applied silently.

use std::path::{Path, PathBuf};

use ide_languages::lsp::ServiceKey;
use ide_languages::lsp::lsp_types::{DiagnosticSeverity, Uri};
use ide_languages::{GrammarId, Highlights, LanguageId, SyntaxEdit};
use ide_text::{Document, DocumentError, Revision, Selection};

pub use crate::fsio::{ExternalVersion, Fingerprint};
use crate::fsio::{ReadError, read_bounded};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DocumentId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskState {
    InSync,
    /// Content changed on disk while the buffer has unsaved edits (or the
    /// change could not be loaded).
    ModifiedOnDisk,
    DeletedOnDisk,
    /// The path now names a symbolic link, folder or special file.
    ReplacedOnDisk,
    /// The file exists but cannot be read (permissions, broken folder).
    Inaccessible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Information,
    Hint,
}

impl Severity {
    /// Sort key: errors first.
    pub fn rank(self) -> u8 {
        self as u8
    }

    pub(crate) fn to_lsp(self) -> DiagnosticSeverity {
        match self {
            Severity::Error => DiagnosticSeverity::ERROR,
            Severity::Warning => DiagnosticSeverity::WARNING,
            Severity::Information => DiagnosticSeverity::INFORMATION,
            Severity::Hint => DiagnosticSeverity::HINT,
        }
    }

    pub(crate) fn from_lsp(severity: Option<DiagnosticSeverity>) -> Self {
        match severity {
            Some(DiagnosticSeverity::WARNING) => Severity::Warning,
            Some(DiagnosticSeverity::INFORMATION) => Severity::Information,
            Some(DiagnosticSeverity::HINT) => Severity::Hint,
            _ => Severity::Error,
        }
    }
}

/// What is known about the text a document's diagnostics describe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiagnosticsFreshness {
    /// No diagnostics received for the current service.
    #[default]
    None,
    /// Published for this exact LSP version; edits since then were mapped.
    Versioned { version: i32, mapped: bool },
    /// The server did not say which version it checked. Shown as received
    /// and cleared on the next edit, never presented as current.
    Unversioned,
}

/// Syntax highlighting received from the worker, plus the edits made since,
/// so older highlights can be shifted until fresh ones arrive.
#[derive(Debug)]
pub(crate) struct SyntaxState {
    pub grammar: GrammarId,
    pub highlights: Option<Highlights>,
    /// Edits after `highlights.revision`, tagged with the revision they led to.
    pub since: Vec<(u64, SyntaxEdit)>,
    /// Too many edits to map: highlights are hidden until fresh ones arrive.
    pub since_overflow: bool,
    /// Revision last posted to the worker.
    pub posted: u64,
    pub has_tree: bool,
    pub failed: Option<String>,
    pub parse_time: Option<std::time::Duration>,
}

/// Edits kept for mapping stale highlights.
pub(crate) const MAX_MAPPED_EDITS: usize = 256;

impl SyntaxState {
    pub(crate) fn new(grammar: GrammarId, revision: u64) -> Self {
        Self {
            grammar,
            highlights: None,
            since: Vec::new(),
            since_overflow: false,
            posted: revision,
            has_tree: false,
            failed: None,
            parse_time: None,
        }
    }

    pub(crate) fn is_current(&self, revision: u64) -> bool {
        self.failed.is_some()
            || self
                .highlights
                .as_ref()
                .is_some_and(|h| h.revision == revision)
    }
}

/// A diagnostic converted to char offsets of the current text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentDiagnostic {
    pub range: std::ops::Range<usize>,
    pub severity: Severity,
    pub message: String,
    pub source: Option<String>,
}

#[derive(Debug)]
pub struct OpenDocument {
    pub id: DocumentId,
    pub path: PathBuf,
    pub language: LanguageId,
    pub text: Document,
    pub selection: Selection,
    pub preferred_column: Option<usize>,
    /// Syntax state mirrored from the background syntax worker.
    pub(crate) syntax: Option<SyntaxState>,
    pub diagnostics: Vec<DocumentDiagnostic>,
    /// How far `diagnostics` can be trusted for the current text.
    pub diagnostics_freshness: DiagnosticsFreshness,
    /// Subtracted from the revision to form the LSP version, so the version
    /// can restart at 0 (by reopening) before it would exceed `i32::MAX`.
    pub(crate) lsp_base: i64,
    pub(crate) uri: Option<Uri>,
    /// Language service this document is registered with, if any.
    pub(crate) service: Option<ServiceKey>,
    /// The version last loaded or saved; `None` before the first save.
    pub(crate) fingerprint: Option<Fingerprint>,
    pub disk_state: DiskState,
    /// The differing version last seen on disk, if it could be read.
    pub(crate) external: Option<ExternalVersion>,
    /// An external version the user chose to overwrite.
    pub(crate) acknowledged: Option<ExternalVersion>,
    /// Created with File → New and never saved: it has no real path yet.
    pub untitled: bool,
}

impl OpenDocument {
    pub fn is_dirty(&self) -> bool {
        self.text.is_dirty()
    }

    pub fn revision(&self) -> Revision {
        self.text.revision()
    }

    /// The disk version this buffer was loaded from or last saved as.
    pub fn disk_version(&self) -> Option<Fingerprint> {
        self.fingerprint
    }

    pub fn file_name(&self) -> String {
        self.path.file_name().map_or_else(
            || self.path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    }

    /// The LSP version for the current text, or `None` once it no longer
    /// fits an `i32` (the document must then be reopened on the server).
    pub(crate) fn checked_lsp_version(&self) -> Option<i32> {
        let revision = i64::try_from(self.text.revision().0).ok()?;
        i32::try_from(revision.checked_sub(self.lsp_base)?).ok()
    }

    /// The LSP version for the current text.
    pub(crate) fn lsp_version(&self) -> i32 {
        self.checked_lsp_version().unwrap_or(i32::MAX)
    }

    /// Keep diagnostics attached to the right text while edits arrive and the
    /// server has not yet republished: shift ranges after the edit, clamp
    /// ranges that overlap it.
    pub(crate) fn shift_diagnostics(&mut self, change: &ide_text::AppliedChange) {
        let removed = change.old_end_char - change.start_char;
        let inserted = change.new_end_char - change.start_char;
        let map = |offset: usize| {
            if offset <= change.start_char {
                offset
            } else if offset >= change.old_end_char {
                offset - removed + inserted
            } else {
                change.start_char
            }
        };
        for diagnostic in &mut self.diagnostics {
            diagnostic.range = map(diagnostic.range.start)..map(diagnostic.range.end);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("{path}: {message}")]
    Io { path: PathBuf, message: String },
    #[error("{path}: {source}")]
    Unsupported {
        path: PathBuf,
        #[source]
        source: DocumentError,
    },
    #[error("{path} is a directory")]
    IsDirectory { path: PathBuf },
    #[error("{path} is a {kind}, not a regular file")]
    NotRegular { path: PathBuf, kind: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SaveError {
    /// The file changed on disk. `external` is the version found, when it
    /// could be read; pass it to `Ide::overwrite` to replace exactly it.
    #[error("{path} changed on disk since it was opened; reload, compare or overwrite explicitly")]
    Conflict {
        path: PathBuf,
        external: Option<ExternalVersion>,
    },
    #[error("refusing to save {path}: {reason}")]
    Unsafe { path: PathBuf, reason: String },
    #[error("could not save {path}: {message}")]
    Io { path: PathBuf, message: String },
    /// A background save of the document has not finished; saving again
    /// now could publish out of order.
    #[error("{path} is still being saved; try again when that save finishes")]
    InProgress { path: PathBuf },
}

/// Read and decode a document through the single bounded reader.
pub(crate) fn read_document(
    path: &Path,
    limit: usize,
) -> Result<(Document, Fingerprint), OpenError> {
    let (bytes, fingerprint) = read_bounded(path, limit).map_err(|err| open_error(path, err))?;
    let document = Document::from_bytes(&bytes).map_err(|source| OpenError::Unsupported {
        path: path.to_path_buf(),
        source,
    })?;
    Ok((document, fingerprint))
}

pub(crate) fn open_error(path: &Path, err: ReadError) -> OpenError {
    let path = path.to_path_buf();
    match err {
        ReadError::NotRegular("directory") => OpenError::IsDirectory { path },
        ReadError::NotRegular(kind) => OpenError::NotRegular { path, kind },
        ReadError::TooLarge { size, limit } => OpenError::Unsupported {
            path,
            source: DocumentError::TooLarge {
                size: usize::try_from(size).unwrap_or(usize::MAX),
                limit,
            },
        },
        other => OpenError::Io {
            path,
            message: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn read_document_rejects_directories_binary_and_oversize() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            read_document(dir.path(), 1024),
            Err(OpenError::IsDirectory { .. })
        ));
        let bin = dir.path().join("x.bin");
        fs::write(&bin, [0u8, 1, 2]).unwrap();
        let err = read_document(&bin, 1024).unwrap_err();
        assert!(err.to_string().contains("binary"), "{err}");
        assert!(matches!(
            read_document(&dir.path().join("nope"), 1024),
            Err(OpenError::Io { .. })
        ));
        let big = dir.path().join("big.txt");
        fs::write(&big, "0123456789").unwrap();
        assert!(matches!(
            read_document(&big, 4),
            Err(OpenError::Unsupported {
                source: DocumentError::TooLarge { .. },
                ..
            })
        ));
    }

    #[test]
    fn read_document_preserves_crlf_and_bom() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.txt");
        fs::write(&path, b"\xEF\xBB\xBFa\r\nb\r\n").unwrap();
        let (doc, fingerprint) = read_document(&path, 1024).unwrap();
        assert_eq!(doc.text(), "a\nb\n");
        assert_eq!(doc.to_bytes(), b"\xEF\xBB\xBFa\r\nb\r\n");
        assert_eq!(fingerprint.len, 9);
    }
}
