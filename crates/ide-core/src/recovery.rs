//! Recovery of unsaved changes after a crash.
//!
//! While a document has unsaved changes, a copy is written (debounced, on
//! the background pool) to `<config>/recovery/`, with private permissions.
//! The copy is removed when the document is saved, its changes are undone,
//! or it is closed without saving. It is **not** removed when the process
//! dies, so the next session can offer it.
//!
//! Each copy is one record file holding its metadata and text, published
//! by one atomic rename, so the two always agree. Work on one record is
//! serialised: a write or removal is submitted only when the previous one
//! for that record finished, so a slow worker can never resurrect a copy
//! that was discarded later. A failed write is reported once and retried.
//!
//! Every running instance owns its records (named after its session) and
//! holds `<session>.lock` while it runs. Another instance never offers,
//! prunes or removes records whose owner is still running.
//!
//! Recovering never touches the file on disk. If the disk still has the
//! version the changes were based on, the file opens with the recovered
//! text as unsaved changes. Otherwise the text opens as an untitled buffer
//! that must be saved with Save As.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ide_text::{Revision, TextSnapshot};
use serde::{Deserialize, Serialize};

use super::{Ide, Notice, PendingJob};
use crate::background::Job;
use crate::documents::{DocumentId, read_document};

/// Bounds of the recovery store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryLimits {
    /// Snapshots kept from earlier sessions; the oldest are removed first.
    pub max_entries: usize,
    /// Larger documents are not snapshotted.
    pub max_entry_bytes: usize,
    /// Bytes kept in the store: earlier sessions' snapshots beyond it are
    /// pruned (oldest first) and this session stops adding new ones.
    pub max_total_bytes: usize,
    /// Older snapshots are removed at startup.
    pub max_age: Duration,
    /// Minimum time between snapshots of one document.
    pub debounce: Duration,
}

impl Default for RecoveryLimits {
    fn default() -> Self {
        Self {
            max_entries: 64,
            max_entry_bytes: 16 * 1024 * 1024,
            max_total_bytes: 256 * 1024 * 1024,
            max_age: Duration::from_secs(14 * 24 * 60 * 60),
            debounce: Duration::from_secs(2),
        }
    }
}

/// Format 1: `<key>.toml` + `<key>.txt` (read for recovery, never written).
const LEGACY_FORMAT: u32 = 1;
/// Format 2: one `<key>.rec` record.
const FORMAT: u32 = 2;
const MAGIC: &str = "sorite-recovery 2\n";
/// Metadata never exceeds this; only this much is read when listing.
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Directory entries looked at when listing the store.
const MAX_SCAN_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyMeta {
    version: u32,
    workspace: Option<PathBuf>,
    path: PathBuf,
    untitled: bool,
    base: Option<(u64, String)>,
    saved_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Meta {
    version: u32,
    /// Session that wrote the record.
    owner: String,
    workspace: Option<PathBuf>,
    path: PathBuf,
    untitled: bool,
    /// Length and content hash of the disk version the changes are based on.
    base: Option<(u64, String)>,
    saved_at: u64,
    text_len: u64,
    text_hash: String,
}

/// A snapshot from an earlier session that can be recovered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredBuffer {
    pub key: String,
    pub path: PathBuf,
    pub untitled: bool,
    pub saved_at: SystemTime,
}

#[derive(Debug)]
pub enum RecoveryJob {
    Write {
        dir: PathBuf,
        key: String,
        meta: Box<MetaDraft>,
        text: TextSnapshot,
    },
    Remove {
        dir: PathBuf,
        key: String,
    },
}

/// Metadata of a write, completed with the text's length and hash on the
/// worker (serialising the text is the expensive part).
#[derive(Debug)]
pub struct MetaDraft {
    owner: String,
    workspace: Option<PathBuf>,
    path: PathBuf,
    untitled: bool,
    base: Option<(u64, String)>,
    saved_at: u64,
}

impl RecoveryJob {
    pub(crate) fn run(&self) -> Result<(), String> {
        match self {
            RecoveryJob::Write {
                dir,
                key,
                meta,
                text,
            } => {
                create_private_dir(dir).map_err(|e| crate::fsio::describe(&e))?;
                let bytes = text.to_bytes();
                let record = encode(meta, &bytes)?;
                crate::fsio::replace_owned_file(&dir.join(format!("{key}.rec")), &record)
                    .map_err(|e| crate::fsio::describe(&e))
            }
            RecoveryJob::Remove { dir, key } => {
                remove_entry(dir, key);
                Ok(())
            }
        }
    }
}

fn encode(draft: &MetaDraft, text: &[u8]) -> Result<Vec<u8>, String> {
    let meta = Meta {
        version: FORMAT,
        owner: draft.owner.clone(),
        workspace: draft.workspace.clone(),
        path: draft.path.clone(),
        untitled: draft.untitled,
        base: draft.base.clone(),
        saved_at: draft.saved_at,
        text_len: text.len() as u64,
        text_hash: hash_hex(&[text]),
    };
    let meta = toml::to_string(&meta).map_err(|e| e.to_string())?;
    if meta.len() > MAX_HEADER_BYTES / 2 {
        return Err("recovery metadata too large".into());
    }
    let mut record = Vec::with_capacity(MAGIC.len() + 16 + meta.len() + text.len());
    record.extend_from_slice(MAGIC.as_bytes());
    record.extend_from_slice(format!("{}\n", meta.len()).as_bytes());
    record.extend_from_slice(meta.as_bytes());
    record.extend_from_slice(text);
    Ok(record)
}

/// Parse a record's header from its first bytes: the metadata and where
/// the text starts.
fn decode_header(bytes: &[u8]) -> Option<(Meta, usize)> {
    let rest = bytes.strip_prefix(MAGIC.as_bytes())?;
    let newline = rest.iter().take(16).position(|b| *b == b'\n')?;
    let len: usize = std::str::from_utf8(&rest[..newline]).ok()?.parse().ok()?;
    let start = MAGIC.len() + newline + 1;
    let meta = std::str::from_utf8(bytes.get(start..start.checked_add(len)?)?).ok()?;
    let meta: Meta = toml::from_str(meta).ok()?;
    (meta.version == FORMAT).then_some((meta, start + len))
}

/// The whole record, validated: the text must match its length and hash.
fn decode(bytes: &[u8]) -> Option<(Meta, &[u8])> {
    let (meta, start) = decode_header(bytes)?;
    let text = &bytes[start..];
    (text.len() as u64 == meta.text_len && hash_hex(&[text]) == meta.text_hash)
        .then_some((meta, text))
}

fn remove_entry(dir: &Path, key: &str) {
    // Legacy: meta first, so text without meta is ignored and pruned.
    for ext in ["rec", "toml", "txt"] {
        let path = dir.join(format!("{key}.{ext}"));
        if let Err(err) = fs::remove_file(&path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("could not remove {}: {err}", path.display());
        }
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(std::io::Error::other(
                "the recovery folder is a link or a file; refusing to use it",
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => fs::create_dir_all(dir)?,
        Err(err) => return Err(err),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn hash_hex(parts: &[&[u8]]) -> String {
    #[allow(deprecated)]
    let mut hasher = std::hash::SipHasher::new();
    for part in parts {
        hasher.write(part);
        hasher.write_u8(0);
    }
    format!("{:016x}", hasher.finish())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Debug)]
struct Tracked {
    key: String,
    /// Revision of the write in flight, if any.
    queued: Option<Revision>,
    /// Revision on disk (the last write that finished successfully).
    committed: Option<Revision>,
    /// When the last write was submitted.
    last_write: Instant,
    /// Bytes of the committed or queued copy.
    bytes: usize,
    /// A failure or skipped write was already reported.
    warned: bool,
}

/// One record found in the store.
#[derive(Debug, Clone)]
struct Entry {
    key: String,
    owner: Option<String>,
    workspace: Option<PathBuf>,
    path: PathBuf,
    untitled: bool,
    saved_at: u64,
    bytes: u64,
}

#[derive(Debug)]
pub(crate) struct RecoveryState {
    dir: PathBuf,
    limits: RecoveryLimits,
    /// Distinguishes this instance's records from other instances'.
    session: String,
    /// Held while this instance runs (`<session>.lock`).
    lock: Option<fs::File>,
    tracked: HashMap<DocumentId, Tracked>,
    /// Records with a write or removal in flight.
    in_flight: HashSet<String>,
    /// Records to remove once their in-flight job finishes.
    pending_remove: HashSet<String>,
    available: Vec<RecoveredBuffer>,
}

impl RecoveryState {
    pub(crate) fn new(dir: PathBuf, limits: RecoveryLimits) -> Self {
        let session = hash_hex(&[
            &std::process::id().to_le_bytes(),
            &SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .to_le_bytes(),
        ]);
        let lock = Self::take_lock(&dir, &session);
        let state = Self {
            dir,
            limits,
            session,
            lock,
            tracked: HashMap::new(),
            in_flight: HashSet::new(),
            pending_remove: HashSet::new(),
            available: Vec::new(),
        };
        state.prune();
        state
    }

    fn take_lock(dir: &Path, session: &str) -> Option<fs::File> {
        create_private_dir(dir).ok()?;
        let file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(dir.join(format!("{session}.lock")))
            .ok()?;
        file.try_lock().ok()?;
        Some(file)
    }

    /// Whether the instance that wrote a record is still running.
    fn is_live(&self, owner: Option<&str>) -> bool {
        let Some(owner) = owner else {
            return false; // legacy records have no owner
        };
        if owner == self.session {
            return true;
        }
        let Ok(file) = fs::File::open(self.dir.join(format!("{owner}.lock"))) else {
            return false;
        };
        matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock))
    }

    /// Records in the store, from at most [`MAX_SCAN_ENTRIES`] directory
    /// entries, reading at most [`MAX_HEADER_BYTES`] of each.
    fn entries(&self) -> Vec<Entry> {
        let Ok(read) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut entries = Vec::new();
        for dir_entry in read.take(MAX_SCAN_ENTRIES).filter_map(Result::ok) {
            let path = dir_entry.path();
            let Some(key) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            match ext {
                "rec" => {
                    let Ok((head, size)) = crate::fsio::read_prefix(&path, MAX_HEADER_BYTES) else {
                        continue;
                    };
                    if let Some((meta, _)) = decode_header(&head) {
                        entries.push(Entry {
                            key,
                            owner: Some(meta.owner),
                            workspace: meta.workspace,
                            path: meta.path,
                            untitled: meta.untitled,
                            saved_at: meta.saved_at,
                            bytes: size,
                        });
                    }
                }
                "toml" => {
                    let Some(meta) = read_legacy_meta(&path) else {
                        continue;
                    };
                    let text = path.with_extension("txt");
                    let Ok(text_meta) = fs::symlink_metadata(&text) else {
                        continue; // metadata without text is never offered
                    };
                    entries.push(Entry {
                        key,
                        owner: None,
                        workspace: meta.workspace,
                        path: meta.path,
                        untitled: meta.untitled,
                        saved_at: meta.saved_at,
                        bytes: text_meta.len(),
                    });
                }
                _ => {}
            }
        }
        entries
    }

    /// At startup: remove expired records and records beyond the count or
    /// byte limits (oldest first), legacy text files without metadata and
    /// lock files of instances that are gone. Records of running instances
    /// are never touched.
    fn prune(&self) {
        let mut entries: Vec<Entry> = self
            .entries()
            .into_iter()
            .filter(|e| !self.is_live(e.owner.as_deref()))
            .collect();
        let cutoff = now_secs().saturating_sub(self.limits.max_age.as_secs());
        entries.sort_by_key(|e| std::cmp::Reverse(e.saved_at));
        let mut total = 0u64;
        for (index, entry) in entries.iter().enumerate() {
            total = total.saturating_add(entry.bytes);
            if entry.saved_at < cutoff
                || index >= self.limits.max_entries
                || total > self.limits.max_total_bytes as u64
            {
                remove_entry(&self.dir, &entry.key);
            }
        }
        let Ok(read) = fs::read_dir(&self.dir) else {
            return;
        };
        for dir_entry in read.take(MAX_SCAN_ENTRIES).filter_map(Result::ok) {
            let path = dir_entry.path();
            match path.extension().and_then(|e| e.to_str()) {
                Some("txt") if !path.with_extension("toml").exists() => {
                    let _ = fs::remove_file(path);
                }
                Some("lock") => {
                    let owner = path.file_stem().and_then(|s| s.to_str());
                    if !self.is_live(owner) {
                        let _ = fs::remove_file(path);
                    }
                }
                _ => {}
            }
        }
    }
}

/// A record read back for recovery.
#[derive(Debug)]
struct Record {
    path: PathBuf,
    untitled: bool,
    base: Option<(u64, String)>,
    text: Vec<u8>,
}

fn read_legacy_meta(path: &Path) -> Option<LegacyMeta> {
    let (bytes, _) = crate::fsio::read_bounded(path, MAX_HEADER_BYTES).ok()?;
    let meta: LegacyMeta = toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()?;
    (meta.version == LEGACY_FORMAT).then_some(meta)
}

impl Ide {
    /// Snapshots from earlier sessions for the open folder (and untitled
    /// buffers), newest first. Snapshots of instances that are still
    /// running are not listed.
    pub fn recoverable(&self) -> &[RecoveredBuffer] {
        &self.recovery.available
    }

    /// Re-read the store for the current folder.
    pub(super) fn scan_recovery(&mut self) {
        let root = self.workspace.as_ref().map(|w| w.root().to_path_buf());
        let mut available: Vec<RecoveredBuffer> = self
            .recovery
            .entries()
            .into_iter()
            .filter(|e| {
                !self.recovery.is_live(e.owner.as_deref())
                    && (e.untitled || (root.is_some() && e.workspace == root))
            })
            .map(|e| RecoveredBuffer {
                key: e.key,
                path: e.path,
                untitled: e.untitled,
                saved_at: UNIX_EPOCH + Duration::from_secs(e.saved_at),
            })
            .collect();
        available.sort_by_key(|b| std::cmp::Reverse(b.saved_at));
        self.recovery.available = available;
    }

    /// Read and validate a record (or a legacy pair).
    fn read_record(&self, key: &str) -> Result<Record, String> {
        let dir = &self.recovery.dir;
        let limit = self
            .recovery
            .limits
            .max_entry_bytes
            .saturating_add(MAX_HEADER_BYTES);
        let record = dir.join(format!("{key}.rec"));
        if record.exists() {
            let (bytes, _) = crate::fsio::read_bounded(&record, limit)
                .map_err(|e| format!("cannot read the snapshot: {e}"))?;
            let (meta, text) =
                decode(&bytes).ok_or("the snapshot is damaged and cannot be recovered")?;
            return Ok(Record {
                path: meta.path,
                untitled: meta.untitled,
                base: meta.base,
                text: text.to_vec(),
            });
        }
        let meta = read_legacy_meta(&dir.join(format!("{key}.toml")))
            .ok_or("that snapshot is no longer available")?;
        let (text, _) = crate::fsio::read_bounded(&dir.join(format!("{key}.txt")), limit)
            .map_err(|e| format!("cannot read the snapshot: {e}"))?;
        Ok(Record {
            path: meta.path,
            untitled: meta.untitled,
            base: meta.base,
            text,
        })
    }

    /// Open a recovered snapshot as unsaved changes. Never writes the file.
    pub fn recover(&mut self, key: &str) -> Result<DocumentId, String> {
        let entry = self
            .recovery
            .available
            .iter()
            .find(|b| b.key == key)
            .cloned()
            .ok_or("that snapshot is no longer available")?;
        let Record {
            path,
            untitled,
            base,
            text: bytes,
        } = self.read_record(key)?;
        if path != entry.path || untitled != entry.untitled {
            return Err("the snapshot changed; reopen the folder to list it again".into());
        }
        let recovered = ide_text::Document::from_bytes(&bytes).map_err(|e| e.to_string())?;
        let text = recovered.text();
        if !entry.untitled && self.documents.values().any(|d| d.path == entry.path) {
            return Err(format!(
                "{} is open; close it before recovering",
                entry.path.display()
            ));
        }
        // Only on top of the exact version the changes were based on.
        let on_disk = (!entry.untitled)
            .then(|| read_document(&entry.path, self.max_document_bytes).ok())
            .flatten()
            .filter(|(_, fp)| {
                let (len, hash) = fp.content_id();
                base.as_ref() == Some(&(len, format!("{hash:016x}")))
            });
        let id = match on_disk {
            Some((document, fingerprint)) => {
                let id = self.insert_document(entry.path.clone(), document, Some(fingerprint));
                self.replace_all_text(id, text);
                id
            }
            None => {
                let id = self.new_untitled();
                self.replace_all_text(id, text);
                if !entry.untitled {
                    self.notices.push(Notice::Warning(format!(
                        "{} changed on disk since; the recovered text opened as a new buffer. Use Save As.",
                        entry.path.display()
                    )));
                }
                id
            }
        };
        // The recovered text is now tracked (and snapshotted) as this
        // session's document; the old record goes.
        self.discard_recovery(key);
        Ok(id)
    }

    /// Delete a snapshot from an earlier session.
    pub fn discard_recovery(&mut self, key: &str) {
        if self.recovery.available.iter().any(|b| b.key == key) {
            self.recovery.available.retain(|b| b.key != key);
            remove_entry(&self.recovery.dir, key);
        }
    }

    fn replace_all_text(&mut self, id: DocumentId, text: String) {
        let Some(doc) = self.documents.get_mut(&id) else {
            return;
        };
        let len = doc.text.len_chars();
        let selection = doc.selection;
        if let Ok(changes) = doc.text.apply(
            vec![ide_text::Edit::replace(0..len, text)],
            selection,
            ide_text::Selection::caret(0),
            ide_text::EditGroupHint::Standalone,
        ) {
            doc.selection = ide_text::Selection::caret(0);
            self.after_changes(id, &changes);
        }
    }

    /// Snapshot changed unsaved documents; drop snapshots of documents that
    /// are clean again. Called from [`Ide::poll`].
    pub(super) fn recovery_tick(&mut self, now: Instant) {
        let limits = self.recovery.limits;
        let root = self.workspace.as_ref().map(|w| w.root().to_path_buf());
        let mut writes = Vec::new();
        let mut removes = Vec::new();
        for doc in self.documents.values() {
            let tracked = self.recovery.tracked.get(&doc.id);
            if !doc.is_dirty() || doc.text.len_bytes() > limits.max_entry_bytes {
                if tracked.is_some() {
                    removes.push(doc.id);
                }
                continue;
            }
            let due = match tracked {
                None => true,
                Some(t) => {
                    t.queued.is_none()
                        && t.committed != Some(doc.revision())
                        && now.duration_since(t.last_write) >= limits.debounce
                }
            };
            if due {
                writes.push(doc.id);
            }
        }
        for id in removes {
            self.recovery_remove(id);
        }
        let mut own_bytes: usize = self.recovery.tracked.values().map(|t| t.bytes).sum();
        for id in writes {
            let doc = &self.documents[&id];
            let key = match self.recovery.tracked.get(&id) {
                Some(t) => t.key.clone(),
                None if doc.untitled => format!("untitled-{}-{}", self.recovery.session, id.0),
                None => hash_hex(&[
                    self.recovery.session.as_bytes(),
                    root.as_deref()
                        .unwrap_or(Path::new(""))
                        .as_os_str()
                        .as_encoded_bytes(),
                    doc.path.as_os_str().as_encoded_bytes(),
                ]),
            };
            // A removal of this record is still running: write after it.
            if self.recovery.in_flight.contains(&key) {
                self.recovery.pending_remove.remove(&key);
                continue;
            }
            let bytes = doc.text.len_bytes();
            let previous = self.recovery.tracked.get(&id).map_or(0, |t| t.bytes);
            if own_bytes.saturating_sub(previous) + bytes > limits.max_total_bytes {
                // Keep the older copy rather than drop it; say so once.
                let tracked = self.recovery.tracked.get_mut(&id);
                if tracked.as_ref().is_none_or(|t| !t.warned) {
                    self.notices.push(Notice::Warning(format!(
                        "the recovery store is full; unsaved changes to {} are not backed up",
                        doc.file_name()
                    )));
                }
                if let Some(t) = tracked {
                    t.warned = true;
                    t.last_write = now;
                }
                continue;
            }
            let meta = MetaDraft {
                owner: self.recovery.session.clone(),
                workspace: root.clone(),
                path: doc.path.clone(),
                untitled: doc.untitled,
                base: doc.fingerprint.map(|fp| {
                    let (len, hash) = fp.content_id();
                    (len, format!("{hash:016x}"))
                }),
                saved_at: now_secs(),
            };
            let job = Job::Recovery(RecoveryJob::Write {
                dir: self.recovery.dir.clone(),
                key: key.clone(),
                meta: Box::new(meta),
                text: doc.text.snapshot(),
            });
            let revision = doc.revision();
            match self.background.submit(job) {
                Ok(job_id) => {
                    self.jobs.insert(
                        job_id,
                        PendingJob::Recovery {
                            key: key.clone(),
                            write: Some((id, revision)),
                        },
                    );
                    self.recovery.in_flight.insert(key.clone());
                    own_bytes = own_bytes.saturating_sub(previous) + bytes;
                    let tracked = self.recovery.tracked.entry(id).or_insert(Tracked {
                        key,
                        queued: None,
                        committed: None,
                        last_write: now,
                        bytes: 0,
                        warned: false,
                    });
                    tracked.queued = Some(revision);
                    tracked.last_write = now;
                    tracked.bytes = bytes;
                }
                // Busy: try again on a later poll.
                Err(_) => break,
            }
        }
    }

    /// A recovery job finished. Records whether the write is on disk,
    /// reports a failure once (the next tick retries), and starts a
    /// removal that waited for it.
    pub(super) fn finish_recovery_job(
        &mut self,
        key: String,
        write: Option<(DocumentId, Revision)>,
        result: Result<(), String>,
    ) {
        self.recovery.in_flight.remove(&key);
        if let Some((id, revision)) = write
            && let Some(tracked) = self.recovery.tracked.get_mut(&id)
            && tracked.key == key
        {
            tracked.queued = None;
            match &result {
                Ok(()) => {
                    tracked.committed = Some(revision);
                    tracked.warned = false;
                }
                Err(message) => {
                    if !tracked.warned {
                        self.notices.push(Notice::Warning(format!(
                            "could not back up unsaved changes ({message}); retrying"
                        )));
                    }
                    tracked.warned = true;
                }
            }
        } else if let Err(message) = &result {
            log::warn!("recovery snapshot: {message}");
        }
        let still_used = self.recovery.tracked.values().any(|t| t.key == key);
        if self.recovery.pending_remove.remove(&key) && !still_used {
            self.submit_recovery_remove(key);
        }
    }

    fn submit_recovery_remove(&mut self, key: String) {
        if self.recovery.in_flight.contains(&key) {
            // Runs after the job in flight, never before it.
            self.recovery.pending_remove.insert(key);
            return;
        }
        let job = Job::Recovery(RecoveryJob::Remove {
            dir: self.recovery.dir.clone(),
            key: key.clone(),
        });
        match self.background.submit(job) {
            Ok(job_id) => {
                self.jobs.insert(
                    job_id,
                    PendingJob::Recovery {
                        key: key.clone(),
                        write: None,
                    },
                );
                self.recovery.in_flight.insert(key);
            }
            // Nothing for this record is in flight, so removing it here
            // cannot race a write. Never leave discarded text behind.
            Err(_) => remove_entry(&self.recovery.dir, &key),
        }
    }

    /// The document was saved, closed or discarded: drop its snapshot.
    pub(super) fn recovery_remove(&mut self, id: DocumentId) {
        if let Some(tracked) = self.recovery.tracked.remove(&id) {
            self.submit_recovery_remove(tracked.key);
        }
    }

    /// The document moved: its snapshot is rewritten under the new key.
    pub(super) fn recovery_relocated(&mut self, id: DocumentId) {
        self.recovery_remove(id);
    }

    /// Simulate a crash in tests: the instance lock is released (as the
    /// operating system does when a process dies) and nothing else is
    /// cleaned up.
    #[doc(hidden)]
    pub fn abandon_for_tests(mut self) {
        self.recovery.lock = None;
        std::mem::forget(self);
    }
}
