//! Find and replace in a document, workspace text search and the file list
//! behind quick open.
//!
//! Workspace search walks the folder on the background pool with the
//! explorer's exclusions, never follows links, skips binary and oversized
//! files, stops at fixed limits and can be cancelled. Nothing is indexed;
//! each search reads the files again.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use regex::{Regex, RegexBuilder};

use super::transaction::{ChangeTarget, EditProposal, FileChange, ProposalSource, TextChange};
use super::{Ide, IdeEvent, PendingJob};
use crate::background::{Busy, Job};
use crate::documents::DocumentId;
use crate::workspace_fs::{
    AccessError, EntryKind, RelPath, Visit, WalkBudget, WalkStop, WorkspaceFs,
};

/// What to look for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchQuery {
    pub pattern: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
}

impl SearchQuery {
    pub fn literal(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            ..Self::default()
        }
    }

    /// The compiled pattern. Patterns are size-limited so a hostile or
    /// mistyped expression cannot exhaust memory.
    pub fn compile(&self) -> Result<Regex, String> {
        if self.pattern.is_empty() {
            return Err("nothing to search for".into());
        }
        let body = if self.regex {
            self.pattern.clone()
        } else {
            regex::escape(&self.pattern)
        };
        let body = if self.whole_word {
            format!(r"\b(?:{body})\b")
        } else {
            body
        };
        RegexBuilder::new(&body)
            .case_insensitive(!self.case_sensitive)
            .multi_line(true)
            .size_limit(1 << 20)
            .dfa_size_limit(1 << 20)
            .build()
            .map_err(|e| e.to_string())
    }
}

/// Bounds of a workspace search. Functional limits, not performance goals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchLimits {
    pub max_files: usize,
    pub max_file_bytes: u64,
    pub max_matches: usize,
    pub max_depth: usize,
    /// Bytes read from disk by one search, all files together.
    pub max_total_bytes: u64,
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            max_files: 50_000,
            max_file_bytes: 2 * 1024 * 1024,
            max_matches: 5_000,
            max_depth: 32,
            max_total_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Matches in one document are capped at this many.
pub const MAX_DOCUMENT_MATCHES: usize = 10_000;

/// One match in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub path: PathBuf,
    /// Zero-based line.
    pub line: usize,
    /// Char range within the line.
    pub columns: Range<usize>,
    /// The line, trimmed to a bounded length for display.
    pub preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchResults {
    pub hits: Vec<SearchHit>,
    pub files_searched: usize,
    /// Why the search stopped early, if it did.
    pub truncated: Option<String>,
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SearchState {
    #[default]
    Idle,
    Running,
    Done(SearchResults),
    Failed(String),
}

#[derive(Debug)]
pub struct SearchJob {
    root: PathBuf,
    /// `None` lists file paths only (quick open).
    regex: Option<Regex>,
    excluded: std::collections::BTreeSet<String>,
    limits: SearchLimits,
    cancel: Arc<AtomicBool>,
}

#[derive(Debug)]
pub enum SearchOutput {
    Text(SearchResults),
    Files(Vec<PathBuf>, Option<String>),
}

impl SearchJob {
    pub(crate) fn run(&self) -> SearchOutput {
        let mut results = SearchResults::default();
        let mut files = Vec::new();
        let cancelled = || self.cancel.load(Ordering::Relaxed);
        let reader = match WorkspaceFs::open(&self.root) {
            Ok(reader) => reader,
            Err(err) => {
                results.truncated = Some(format!("the folder cannot be read: {err}"));
                return self.output(files, results);
            }
        };
        let budget = WalkBudget {
            // Entries of any kind, so a folder with millions of entries and
            // few files still stops.
            max_entries: self.limits.max_files.saturating_mul(4),
            max_depth: self.limits.max_depth,
            max_dir_entries: self.limits.max_files,
        };
        let mut seen_files = 0usize;
        let mut bytes_read = 0u64;
        let mut limit_reason = None;
        let stop = reader.walk(
            &RelPath::default(),
            &budget,
            &cancelled,
            &mut |rel, kind| {
                let name = rel
                    .file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default();
                if kind == EntryKind::Dir {
                    return if self.excluded.contains(name.as_ref()) {
                        Visit::Skip
                    } else {
                        Visit::Continue
                    };
                }
                seen_files += 1;
                if seen_files > self.limits.max_files {
                    limit_reason = Some(format!("stopped after {} files", self.limits.max_files));
                    return Visit::Stop;
                }
                match &self.regex {
                    None => files.push(reader.join(rel)),
                    Some(regex) => {
                        if bytes_read >= self.limits.max_total_bytes {
                            limit_reason = Some(format!(
                                "stopped after reading {} MiB",
                                self.limits.max_total_bytes / (1024 * 1024)
                            ));
                            return Visit::Stop;
                        }
                        let left = self.limits.max_total_bytes - bytes_read;
                        if self.search_file(
                            &reader,
                            rel,
                            regex,
                            left,
                            &mut bytes_read,
                            &mut results,
                        ) {
                            if !results.cancelled {
                                limit_reason = Some(format!(
                                    "stopped after {} matches",
                                    self.limits.max_matches
                                ));
                            }
                            return Visit::Stop;
                        }
                    }
                }
                Visit::Continue
            },
        );
        match stop {
            Ok(Some(WalkStop::Cancelled)) => results.cancelled = true,
            Ok(Some(WalkStop::Depth)) => {
                results.truncated = Some("folders nested too deeply were skipped".into());
            }
            Ok(Some(WalkStop::Entries | WalkStop::DirEntries)) => {
                results.truncated = Some("stopped after visiting too many entries".into());
            }
            Ok(Some(WalkStop::Visitor) | None) => {}
            Err(err) => results.truncated = Some(format!("the folder cannot be read: {err}")),
        }
        if limit_reason.is_some() {
            results.truncated = limit_reason;
        }
        results.files_searched = seen_files.min(self.limits.max_files);
        self.output(files, results)
    }

    fn output(&self, files: Vec<PathBuf>, results: SearchResults) -> SearchOutput {
        match self.regex {
            None => SearchOutput::Files(files, results.truncated),
            Some(_) => SearchOutput::Text(results),
        }
    }

    /// Search one file; `true` when the match limit is reached or the
    /// search was cancelled.
    fn search_file(
        &self,
        reader: &WorkspaceFs,
        rel: &RelPath,
        regex: &Regex,
        left: u64,
        bytes_read: &mut u64,
        results: &mut SearchResults,
    ) -> bool {
        let cancelled = || self.cancel.load(Ordering::Relaxed);
        let limit = usize::try_from(self.limits.max_file_bytes.min(left)).unwrap_or(usize::MAX);
        let bytes = match reader.read(rel, limit, &cancelled) {
            Ok(bytes) => {
                *bytes_read += bytes.len() as u64;
                bytes
            }
            Err(AccessError::Cancelled) => {
                results.cancelled = true;
                return true;
            }
            Err(_) => return false,
        };
        // Binary files (NUL in the first 8 KiB) and non-UTF-8 are skipped.
        if bytes.iter().take(8192).any(|b| *b == 0) {
            return false;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return false;
        };
        let path = reader.join(rel);
        for (line_no, line) in text.lines().enumerate() {
            // Checked on every line, matching or not.
            if line_no % 256 == 0 && cancelled() {
                results.cancelled = true;
                return true;
            }
            for m in regex.find_iter(line) {
                if cancelled() {
                    results.cancelled = true;
                    return true;
                }
                let start = line[..m.start()].chars().count();
                let len = m.as_str().chars().count();
                results.hits.push(SearchHit {
                    path: path.clone(),
                    line: line_no,
                    columns: start..start + len,
                    preview: line.chars().take(400).collect(),
                });
                if results.hits.len() >= self.limits.max_matches {
                    return true;
                }
            }
        }
        false
    }
}

/// Quick-open score: every query char appears in order; consecutive and
/// file-name matches score higher. `None` if it does not match.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i64> {
    let query: Vec<char> = query
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if query.is_empty() {
        return Some(0);
    }
    let lower: Vec<char> = candidate.to_lowercase().chars().collect();
    let name_start = candidate
        .rfind(['/', '\\'])
        .map_or(0, |i| candidate[..=i].chars().count());
    let mut score = 0i64;
    let mut qi = 0;
    let mut previous: Option<usize> = None;
    for (i, c) in lower.iter().enumerate() {
        if qi < query.len() && *c == query[qi] {
            score += 1;
            if previous == Some(i.wrapping_sub(1)) {
                score += 5;
            }
            if i >= name_start {
                score += 3;
            }
            if i == name_start {
                score += 8;
            }
            previous = Some(i);
            qi += 1;
        }
    }
    (qi == query.len()).then(|| score * 1000 - lower.len() as i64)
}

impl Ide {
    /// Char ranges of matches in a document, at most
    /// [`MAX_DOCUMENT_MATCHES`].
    pub fn find_in_document(
        &self,
        id: DocumentId,
        query: &SearchQuery,
    ) -> Result<Vec<Range<usize>>, String> {
        let doc = self.document(id).ok_or("the document is closed")?;
        let regex = query.compile()?;
        let text = doc.text.text();
        Ok(regex
            .find_iter(&text)
            .filter(|m| !m.as_str().is_empty())
            .take(MAX_DOCUMENT_MATCHES)
            .map(|m| doc.text.byte_to_char(m.start())..doc.text.byte_to_char(m.end()))
            .collect())
    }

    /// Select the next match after the selection, wrapping around.
    pub fn find_next(
        &mut self,
        id: DocumentId,
        query: &SearchQuery,
        backwards: bool,
    ) -> Result<bool, String> {
        let matches = self.find_in_document(id, query)?;
        let doc = self.document(id).ok_or("the document is closed")?;
        let selection = doc.selection;
        let next = if backwards {
            matches
                .iter()
                .rev()
                .find(|r| r.end <= selection.start())
                .or_else(|| matches.last())
        } else {
            matches
                .iter()
                .find(|r| r.start >= selection.end() && *r != &selection.range())
                .or_else(|| matches.first())
        };
        match next.cloned() {
            Some(range) => {
                self.set_selection(id, ide_text::Selection::new(range.start, range.end));
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Replace the selected match (if the selection is a match) and select
    /// the next one. Returns whether something was replaced.
    pub fn replace_next(
        &mut self,
        id: DocumentId,
        query: &SearchQuery,
        replacement: &str,
    ) -> Result<bool, String> {
        let matches = self.find_in_document(id, query)?;
        let doc = self.document(id).ok_or("the document is closed")?;
        let selected = doc.selection.range();
        let replaced = if matches.contains(&selected) {
            let new_text = expand(
                query,
                &doc.text.slice_to_string(selected.clone()),
                replacement,
            )?;
            self.replace_ranges(id, vec![(selected, new_text)], "Replace")?;
            true
        } else {
            false
        };
        self.find_next(id, query, false)?;
        Ok(replaced)
    }

    /// Replace every match as one undoable step. Returns the count.
    pub fn replace_all(
        &mut self,
        id: DocumentId,
        query: &SearchQuery,
        replacement: &str,
    ) -> Result<usize, String> {
        let matches = self.find_in_document(id, query)?;
        let doc = self.document(id).ok_or("the document is closed")?;
        let edits = matches
            .iter()
            .map(|r| {
                let found = doc.text.slice_to_string(r.clone());
                expand(query, &found, replacement).map(|t| (r.clone(), t))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let count = edits.len();
        if count > 0 {
            self.replace_ranges(id, edits, "Replace all")?;
        }
        Ok(count)
    }

    fn replace_ranges(
        &mut self,
        id: DocumentId,
        edits: Vec<(Range<usize>, String)>,
        title: &str,
    ) -> Result<(), String> {
        let doc = self.document(id).ok_or("the document is closed")?;
        let proposal = EditProposal {
            title: title.to_owned(),
            source: ProposalSource::User,
            explanation: String::new(),
            evidence: Vec::new(),
            changes: vec![FileChange {
                target: ChangeTarget::Document {
                    id,
                    revision: doc.revision(),
                },
                edits: edits
                    .into_iter()
                    .map(|(r, t)| TextChange::chars(r, t))
                    .collect(),
            }],
        };
        self.apply_proposal(&proposal, &|_, _| true)
            .map(|_| ())
            .map_err(|c| {
                c.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            })
    }

    /// A reviewable proposal replacing every hit of the last search. Each
    /// edit carries the matched text, so a file that changed since the
    /// search is refused rather than edited blindly.
    pub fn proposal_from_search(
        &self,
        query: &SearchQuery,
        replacement: &str,
    ) -> Result<EditProposal, String> {
        let SearchState::Done(results) = &self.search.state else {
            return Err("search first".into());
        };
        let mut changes: Vec<FileChange> = Vec::new();
        for hit in &results.hits {
            let found: String = hit
                .preview
                .chars()
                .skip(hit.columns.start)
                .take(hit.columns.len())
                .collect();
            if found.chars().count() != hit.columns.len() {
                continue; // beyond the stored preview; not replaceable here
            }
            let new_text = expand(query, &found, replacement)?;
            let edit = TextChange {
                range: super::transaction::ChangeRange::LineColumns {
                    line: hit.line,
                    columns: hit.columns.clone(),
                },
                new_text,
                expected: Some(found),
            };
            let target = match self.documents.values().find(|d| d.path == hit.path) {
                Some(doc) => ChangeTarget::Document {
                    id: doc.id,
                    revision: doc.revision(),
                },
                None => ChangeTarget::File {
                    path: hit.path.clone(),
                    version: None,
                },
            };
            match changes.iter_mut().find(|c| c.target == target) {
                Some(change) => change.edits.push(edit),
                None => changes.push(FileChange {
                    target,
                    edits: vec![edit],
                }),
            }
        }
        Ok(EditProposal {
            title: format!("Replace \"{}\" with \"{replacement}\"", query.pattern),
            source: ProposalSource::User,
            explanation: format!(
                "{} matches in {} files",
                changes.iter().map(|c| c.edits.len()).sum::<usize>(),
                changes.len()
            ),
            evidence: Vec::new(),
            changes,
        })
    }

    /// Search the open folder in the background; cancels a running search.
    /// Results arrive as [`IdeEvent::Changed`] and [`Ide::search_state`].
    pub fn search_workspace(
        &mut self,
        query: &SearchQuery,
        limits: SearchLimits,
    ) -> Result<(), String> {
        let regex = query.compile()?;
        self.start_walk(Some(regex), limits)
            .map_err(|e| e.to_string())
    }

    /// Stop the running search; its partial results are dropped.
    pub fn cancel_search(&mut self) {
        if let Some(cancel) = self.search.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if self.search.state == SearchState::Running {
            self.search.state = SearchState::Idle;
        }
    }

    pub fn search_state(&self) -> &SearchState {
        &self.search.state
    }

    /// Start listing the folder's files for quick open (cached until the
    /// folder changes).
    pub fn request_file_list(&mut self) -> Result<(), Busy> {
        if self.search.files.is_some() || self.search.listing {
            return Ok(());
        }
        self.search.listing = true;
        let result = self.start_walk(None, SearchLimits::default());
        if result.is_err() {
            self.search.listing = false;
        }
        result
    }

    /// Files matching a quick-open query, best first. Empty until the list
    /// requested with [`Ide::request_file_list`] has arrived.
    pub fn quick_open(&self, query: &str, limit: usize) -> Vec<PathBuf> {
        let Some(files) = &self.search.files else {
            return Vec::new();
        };
        let root = self.workspace.as_ref().map(|w| w.root().to_path_buf());
        let mut scored: Vec<(i64, &PathBuf)> = files
            .iter()
            .filter_map(|p| {
                let shown = root
                    .as_ref()
                    .and_then(|r| p.strip_prefix(r).ok())
                    .unwrap_or(p)
                    .to_string_lossy()
                    .into_owned();
                fuzzy_score(query, &shown).map(|s| (s, p))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, p)| p.clone())
            .collect()
    }

    /// Forget cached files (after file operations or a folder change).
    pub(super) fn invalidate_file_list(&mut self) {
        self.search.files = None;
        self.search.listing = false;
    }

    /// Put the caret at a one-based line (and column), clamped to the
    /// document, on a character boundary.
    pub fn go_to_line(&mut self, id: DocumentId, line: usize, column: Option<usize>) {
        let Some(doc) = self.document(id) else {
            return;
        };
        let last = doc.text.len_lines().saturating_sub(1);
        let line = line.saturating_sub(1).min(last);
        let column = column.unwrap_or(1).saturating_sub(1);
        let offset = doc
            .text
            .position_to_char(ide_text::TextPosition::new(line, column));
        let offset = doc.text.snap_to_grapheme(offset);
        self.set_selection(id, ide_text::Selection::caret(offset));
    }

    fn start_walk(&mut self, regex: Option<Regex>, limits: SearchLimits) -> Result<(), Busy> {
        let Some(workspace) = &self.workspace else {
            return Ok(());
        };
        let text = regex.is_some();
        let cancel = Arc::new(AtomicBool::new(false));
        let job = SearchJob {
            root: workspace.root().to_path_buf(),
            regex,
            excluded: workspace.tree.excluded().clone(),
            limits,
            cancel: Arc::clone(&cancel),
        };
        let id = self.background.submit(Job::Search(job))?;
        let generation = text.then(|| {
            self.cancel_search();
            self.search.cancel = Some(cancel);
            self.search.state = SearchState::Running;
            self.search.generation += 1;
            self.search.generation
        });
        self.jobs.insert(
            id,
            PendingJob::Search {
                epoch: self.workspace_epoch,
                generation,
            },
        );
        Ok(())
    }

    pub(super) fn finish_search(
        &mut self,
        epoch: u64,
        generation: Option<u64>,
        output: SearchOutput,
        events: &mut Vec<IdeEvent>,
    ) {
        if epoch != self.workspace_epoch {
            return;
        }
        if generation.is_some_and(|g| g != self.search.generation) {
            return; // a newer search replaced this one
        }
        match output {
            SearchOutput::Files(files, _) => {
                self.search.listing = false;
                self.search.files = Some(files);
            }
            SearchOutput::Text(results) => {
                if results.cancelled || self.search.state != SearchState::Running {
                    return;
                }
                self.search.cancel = None;
                self.search.state = SearchState::Done(results);
            }
        }
        events.push(IdeEvent::Changed);
    }
}

/// The replacement text for one match: `$1`-style groups in regex mode.
fn expand(query: &SearchQuery, found: &str, replacement: &str) -> Result<String, String> {
    if !query.regex {
        return Ok(replacement.to_owned());
    }
    let regex = query.compile()?;
    Ok(regex.replace(found, replacement).into_owned())
}

#[derive(Debug, Default)]
pub(crate) struct SearchStateHolder {
    state: SearchState,
    cancel: Option<Arc<AtomicBool>>,
    files: Option<Vec<PathBuf>>,
    listing: bool,
    generation: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_whole_word_and_case_options() {
        let q = SearchQuery {
            pattern: "a.b".into(),
            ..SearchQuery::default()
        };
        assert!(q.compile().unwrap().is_match("A.B"));
        assert!(!q.compile().unwrap().is_match("axb"), "literal dot");
        let q = SearchQuery {
            pattern: "id".into(),
            whole_word: true,
            case_sensitive: true,
            ..SearchQuery::default()
        };
        let r = q.compile().unwrap();
        assert!(r.is_match("an id here"));
        assert!(!r.is_match("idea"));
        assert!(!r.is_match("ID"));
        assert!(SearchQuery::literal("").compile().is_err());
        let bad = SearchQuery {
            pattern: "(".into(),
            regex: true,
            ..SearchQuery::default()
        };
        assert!(bad.compile().is_err());
    }

    #[test]
    fn fuzzy_prefers_file_names_and_runs() {
        let a = fuzzy_score("main", "src/main.rs").unwrap();
        let b = fuzzy_score("main", "src/domain/lib.rs");
        assert!(b.is_none_or(|b| a > b));
        assert!(fuzzy_score("xyz", "src/main.rs").is_none());
        assert!(fuzzy_score("smr", "src/main.rs").is_some());
    }
}
