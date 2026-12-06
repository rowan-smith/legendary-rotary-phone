//! Bounded background file work.
//!
//! A small fixed pool runs file-system jobs (open, reload, save, external
//! change probes, directory listings) so the UI thread never waits on a
//! disk, network share or antivirus scanner. The pool knows nothing about
//! documents: the session tags each job and decides, when the result is
//! taken, whether it still applies.
//!
//! Bounds: a fixed number of threads, a cap on jobs submitted and not yet
//! taken back, and a cap on bytes held by queued saves. Cancelled jobs that
//! have not started are skipped.
//!
//! Long scans (workspace search, agent listing and search, project
//! discovery) run on their own small pool, so a slow scan never holds the
//! workers that open and save documents. Cancellation is checked between
//! entries and reads; a single slow kernel call is not interrupted.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded, unbounded};
use ide_text::{Document, TextSnapshot};

use crate::documents::OpenError;
use crate::fsio::{ExternalVersion, Fingerprint, Probe, WriteError};
use crate::workspace::{ExpandJob, Listing};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundLimits {
    pub workers: usize,
    /// Jobs submitted and whose results were not yet taken.
    pub max_in_flight: usize,
    /// Text held by saves and recovery writes that have not finished.
    pub max_save_bytes: usize,
    /// Bytes reserved by reads (open, reload, change probe) whose result
    /// was not yet taken: each reserves its read limit (a probe, the size
    /// it expects), so documents waiting in the result queue are bounded.
    pub max_read_bytes: usize,
    /// Workers for long scans, separate from `workers`.
    pub scan_workers: usize,
}

impl Default for BackgroundLimits {
    fn default() -> Self {
        Self {
            workers: 2,
            max_in_flight: 64,
            max_save_bytes: 256 * 1024 * 1024,
            max_read_bytes: 512 * 1024 * 1024,
            scan_workers: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(u64);

pub(crate) enum Job {
    /// Canonicalise, read and decode a file.
    Open {
        path: PathBuf,
        limit: usize,
    },
    /// Read and decode a file already open.
    Reload {
        path: PathBuf,
        limit: usize,
    },
    /// Serialise a snapshot and write it with conflict checks.
    Save {
        path: PathBuf,
        snapshot: TextSnapshot,
        allowed: Vec<ExternalVersion>,
        limit: usize,
    },
    /// Compare the file with the known (and acknowledged) version.
    Probe {
        path: PathBuf,
        known: Fingerprint,
        acknowledged: Option<Fingerprint>,
        limit: usize,
    },
    List(ExpandJob),
    /// List the workspace within limits and ask project providers what
    /// they find. Reads names and small manifests only.
    Discover {
        root: PathBuf,
        limits: ide_languages::provider::SnapshotLimits,
        providers: Vec<std::sync::Arc<dyn ide_languages::provider::LanguageProvider>>,
        /// Task provider of each language, asked about its projects.
        task_providers: Vec<(
            ide_languages::LanguageId,
            std::sync::Arc<dyn ide_languages::provider::LanguageProvider>,
        )>,
        cancel: ide_languages::provider::CancelToken,
    },
    /// Create, rename or delete in the workspace (checked by the caller).
    FileOp(crate::session::fileops::FileOp),
    /// Search the workspace or list its files.
    Search(crate::session::search::SearchJob),
    /// Write or remove a recovery snapshot.
    Recovery(crate::session::recovery::RecoveryJob),
    /// List or search the workspace for an agent tool.
    AgentScan(crate::ai_tools::ScanJob),
    /// Occupy a worker (tests: prove the caller never waits on workers).
    Delay(std::time::Duration),
    /// Occupy a scan worker (tests).
    DelayScan(std::time::Duration),
}

impl Job {
    /// Text a write job holds until it finishes.
    fn write_bytes(&self) -> usize {
        match self {
            Job::Save { snapshot, .. } => snapshot.rope.len_bytes(),
            Job::Recovery(crate::session::recovery::RecoveryJob::Write { text, .. }) => {
                text.rope.len_bytes()
            }
            _ => 0,
        }
    }

    /// Bytes a read job may produce, reserved until its result is taken.
    fn read_bytes(&self) -> usize {
        match self {
            Job::Open { limit, .. } | Job::Reload { limit, .. } => *limit,
            Job::Probe { known, limit, .. } => {
                usize::try_from(known.len).unwrap_or(usize::MAX).min(*limit)
            }
            _ => 0,
        }
    }

    /// Runs on the scan pool rather than the file-work pool.
    fn is_scan(&self) -> bool {
        matches!(
            self,
            Job::Search(_) | Job::AgentScan(_) | Job::Discover { .. } | Job::DelayScan(_)
        )
    }
}

pub(crate) enum Outcome {
    Opened(Result<(PathBuf, Document, Fingerprint), OpenError>),
    Reloaded(Result<(Document, Fingerprint), OpenError>),
    Saved(Result<Fingerprint, WriteError>),
    Probed(Probe),
    Listed(Listing),
    Discovered(
        Result<ide_languages::provider::DiscoveryReport, ide_languages::provider::ProviderError>,
    ),
    FileOpDone(Result<(), String>),
    Searched(crate::session::search::SearchOutput),
    AgentScanned(Result<ide_ai::tools::ToolOutput, ide_ai::tools::ToolError>),
    /// Cancelled before it started.
    Skipped,
}

/// Why a job was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Busy {
    #[error("too much file work is already queued; try again shortly")]
    Queue,
    #[error("too much unsaved text is already being written; try again shortly")]
    SaveBytes,
    #[error("too many files are already being read; try again shortly")]
    ReadBytes,
    #[error("background file work is unavailable")]
    Stopped,
}

struct Queued {
    id: JobId,
    job: Job,
    cancelled: Arc<AtomicBool>,
}

pub(crate) struct Background {
    jobs: Option<Sender<Queued>>,
    scans: Option<Sender<Queued>>,
    results: Receiver<(JobId, Outcome)>,
    cancel: Mutex<HashMap<JobId, Arc<AtomicBool>>>,
    in_flight: usize,
    save_bytes: Arc<AtomicUsize>,
    /// Read reservations by job, released when the result is taken.
    reads: HashMap<JobId, usize>,
    read_bytes: usize,
    limits: BackgroundLimits,
    next: u64,
    workers: Vec<thread::JoinHandle<()>>,
}

impl std::fmt::Debug for Background {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Background")
            .field("in_flight", &self.in_flight)
            .finish_non_exhaustive()
    }
}

impl Background {
    pub(crate) fn new(limits: BackgroundLimits, waker: Arc<dyn Fn() + Send + Sync>) -> Self {
        // Bounded by construction: one result per accepted job, and
        // accepted jobs are capped by `max_in_flight` until taken.
        let (result_tx, results) = unbounded();
        let save_bytes = Arc::new(AtomicUsize::new(0));
        let mut workers = Vec::new();
        let mut pool = |name: &str, count: usize| {
            // Capacity covers every job allowed in flight, so `try_send`
            // only fails when the in-flight check would have refused anyway.
            let (tx, rx) = bounded::<Queued>(limits.max_in_flight.max(1));
            let mut started = 0;
            for n in 0..count.max(1) {
                let rx: Receiver<Queued> = rx.clone();
                let result_tx: Sender<(JobId, Outcome)> = result_tx.clone();
                let waker = Arc::clone(&waker);
                let save_bytes = Arc::clone(&save_bytes);
                let spawned = thread::Builder::new()
                    .name(format!("{name}-{n}"))
                    .spawn(move || work(rx, result_tx, save_bytes, waker));
                match spawned {
                    Ok(handle) => {
                        workers.push(handle);
                        started += 1;
                    }
                    Err(err) => log::error!("could not start a {name} worker: {err}"),
                }
            }
            (started > 0).then_some(tx)
        };
        let jobs = pool("file-work", limits.workers);
        let scans = pool("scan", limits.scan_workers);
        Self {
            jobs,
            scans,
            results,
            cancel: Mutex::default(),
            in_flight: 0,
            save_bytes,
            reads: HashMap::new(),
            read_bytes: 0,
            limits,
            next: 0,
            workers,
        }
    }

    pub(crate) fn submit(&mut self, job: Job) -> Result<JobId, Busy> {
        let queue = if job.is_scan() {
            &self.scans
        } else {
            &self.jobs
        };
        let Some(jobs) = queue else {
            return Err(Busy::Stopped);
        };
        if self.in_flight >= self.limits.max_in_flight {
            return Err(Busy::Queue);
        }
        let reserve = job.read_bytes();
        // As with saves, a single read larger than the budget is allowed
        // when nothing else is being read.
        if reserve > 0
            && self.read_bytes > 0
            && self.read_bytes + reserve > self.limits.max_read_bytes
        {
            return Err(Busy::ReadBytes);
        }
        let size = job.write_bytes();
        if size > 0 {
            let held = self.save_bytes.fetch_add(size, Ordering::SeqCst);
            // A single save larger than the cap is allowed when nothing
            // else is being written, so big files can always be saved.
            if held > 0 && held + size > self.limits.max_save_bytes {
                self.save_bytes.fetch_sub(size, Ordering::SeqCst);
                return Err(Busy::SaveBytes);
            }
        }
        self.next += 1;
        let id = JobId(self.next);
        let cancelled = Arc::new(AtomicBool::new(false));
        match jobs.try_send(Queued {
            id,
            job,
            cancelled: Arc::clone(&cancelled),
        }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.save_bytes.fetch_sub(size, Ordering::SeqCst);
                return Err(Busy::Queue);
            }
            Err(TrySendError::Disconnected(_)) => {
                self.save_bytes.fetch_sub(size, Ordering::SeqCst);
                return Err(Busy::Stopped);
            }
        }
        self.in_flight += 1;
        if reserve > 0 {
            self.read_bytes += reserve;
            self.reads.insert(id, reserve);
        }
        self.cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, cancelled);
        Ok(id)
    }

    /// Skip a job if it has not started. Its result, if any, is still
    /// returned by [`Background::take`] and must be ignored by the caller.
    pub(crate) fn cancel(&self, id: JobId) {
        if let Some(flag) = self
            .cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
        {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Finished jobs, without waiting.
    pub(crate) fn take(&mut self) -> Vec<(JobId, Outcome)> {
        let done: Vec<_> = self.results.try_iter().collect();
        self.forget(&done);
        done
    }

    /// Wait for at least one result (tests and headless use).
    pub(crate) fn take_blocking(&mut self, timeout: std::time::Duration) -> Vec<(JobId, Outcome)> {
        let mut done = Vec::new();
        if self.in_flight > 0
            && let Ok(first) = self.results.recv_timeout(timeout)
        {
            done.push(first);
            done.extend(self.results.try_iter());
        }
        self.forget(&done);
        done
    }

    fn forget(&mut self, done: &[(JobId, Outcome)]) {
        self.in_flight = self.in_flight.saturating_sub(done.len());
        for (id, _) in done {
            if let Some(reserved) = self.reads.remove(id) {
                self.read_bytes -= reserved;
            }
        }
        let mut cancel = self.cancel.lock().unwrap_or_else(|p| p.into_inner());
        for (id, _) in done {
            cancel.remove(id);
        }
    }

    /// Bytes held by writes and reserved by reads in flight.
    pub(crate) fn held_bytes(&self) -> (usize, usize) {
        (self.save_bytes.load(Ordering::SeqCst), self.read_bytes)
    }

    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        // Closing the queue ends the workers after their current job; a
        // save in progress is completed rather than abandoned half-way.
        // Scans still running are told to stop by their owners' cancel.
        self.jobs = None;
        self.scans = None;
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn work(
    rx: Receiver<Queued>,
    result_tx: Sender<(JobId, Outcome)>,
    save_bytes: Arc<AtomicUsize>,
    waker: Arc<dyn Fn() + Send + Sync>,
) {
    for queued in rx {
        let size = queued.job.write_bytes();
        let outcome = if queued.cancelled.load(Ordering::SeqCst) {
            None
        } else {
            Some(run(queued.job))
        };
        save_bytes.fetch_sub(size, Ordering::SeqCst);
        // Cancelled jobs still report, so the in-flight count drops when
        // the caller takes the result.
        let outcome = outcome.unwrap_or(Outcome::Skipped);
        if result_tx.send((queued.id, outcome)).is_err() {
            return;
        }
        waker();
    }
}

fn run(job: Job) -> Outcome {
    match job {
        Job::Open { path, limit } => Outcome::Opened(open(&path, limit)),
        Job::Reload { path, limit } => {
            Outcome::Reloaded(crate::documents::read_document(&path, limit))
        }
        Job::Save {
            path,
            snapshot,
            allowed,
            limit,
        } => {
            let bytes = snapshot.to_bytes();
            Outcome::Saved(crate::fsio::save_checked(
                &path,
                &bytes,
                &allowed,
                limit.max(bytes.len()),
            ))
        }
        Job::Probe {
            path,
            known,
            acknowledged,
            limit,
        } => Outcome::Probed(probe_file(&path, &known, acknowledged, limit)),
        Job::List(job) => Outcome::Listed(job.run()),
        Job::FileOp(op) => Outcome::FileOpDone(op.run()),
        Job::Search(job) => Outcome::Searched(job.run()),
        Job::Recovery(job) => Outcome::FileOpDone(job.run()),
        Job::Discover {
            root,
            limits,
            providers,
            task_providers,
            cancel,
        } => Outcome::Discovered(
            ide_languages::provider::WorkspaceSnapshot::scan(&root, &limits, &cancel)
                .and_then(|snapshot| {
                    ide_languages::provider::discover_all(&providers, &snapshot, &cancel)
                })
                .and_then(|mut report| {
                    ide_languages::provider::discover_tasks(&mut report, &task_providers, &cancel)?;
                    Ok(report)
                }),
        ),
        Job::AgentScan(job) => Outcome::AgentScanned(job.run()),
        Job::Delay(duration) | Job::DelayScan(duration) => {
            thread::sleep(duration);
            Outcome::Skipped
        }
    }
}

fn open(
    path: &std::path::Path,
    limit: usize,
) -> Result<(PathBuf, Document, Fingerprint), OpenError> {
    let canonical = crate::workspace::canonicalize(path).map_err(|err| OpenError::Io {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;
    let (document, fingerprint) = crate::documents::read_document(&canonical, limit)?;
    Ok((canonical, document, fingerprint))
}

/// Compare a file with the known version. A version the user acknowledged
/// (chose to overwrite) is not reported again.
pub(crate) fn probe_file(
    path: &std::path::Path,
    known: &Fingerprint,
    acknowledged: Option<Fingerprint>,
    limit: usize,
) -> Probe {
    if let Some(ack) = acknowledged
        && matches!(
            crate::fsio::probe(path, &ack, limit),
            Probe::Unchanged | Probe::Refreshed(_)
        )
    {
        return Probe::Unchanged;
    }
    crate::fsio::probe(path, known, limit)
}
