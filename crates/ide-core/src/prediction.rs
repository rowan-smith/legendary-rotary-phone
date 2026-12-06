//! Predictive debugging: while a debug session is paused, the paused
//! frame's language provider predicts what the next statements do
//! ([`ide_languages::predict`]).
//!
//! The core owns the schedule. Each stop, frame, document revision and
//! set of observed locals is one *context*; at most one worker thread
//! predicts at a time, a newer context cancels it and waits in a single
//! slot, and a result is shown only while its context is still the
//! current one. Results are cached by the whole context, so switching
//! back to a frame shows its prediction at once.
//!
//! The worker reads the file and checks it against what was running (the
//! content hash taken at launch, and the build time of compiled programs)
//! before predicting; a mismatch is reported instead of a prediction. It
//! never talks to the debugger. Listing the frame's locals is a normal
//! inspection request: the core makes it only when the adapter's plan
//! says listing locals runs no program code, and otherwise uses locals
//! only once the user has opened them.

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use ide_debug::{Children, SessionState};
use ide_languages::LanguageId;
use ide_languages::predict::{
    BuildFacts, Local, OpaqueLocal, PredictInput, PredictLimits, PredictResult,
};
use ide_languages::provider::{CancelToken, LanguageProvider, ProviderId, ProviderRole};

use super::Ide;

/// Results kept for contexts seen recently.
const CACHE_ENTRIES: usize = 8;

/// `[prediction]` in settings: on by default, with per-language
/// overrides (`languages = { rust = false }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PredictionSettings {
    pub enabled: bool,
    pub languages: std::collections::BTreeMap<String, bool>,
}

impl Default for PredictionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            languages: std::collections::BTreeMap::new(),
        }
    }
}

impl PredictionSettings {
    pub fn enabled_for(&self, language: &str) -> bool {
        self.languages
            .get(language)
            .copied()
            .unwrap_or(self.enabled)
    }
}

/// What the UI shows for the current stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PredictionView {
    /// Not paused, or nothing to say.
    Hidden,
    /// Turned off (globally or for this language).
    Off,
    /// Being computed (or waiting for locals or source evidence).
    Waiting,
    /// Cannot predict here, and why.
    Unavailable(String),
    Ready {
        path: PathBuf,
        result: Arc<PredictResult>,
    },
}

impl PredictionView {
    /// The result for `path`, if one is shown.
    pub fn for_path(&self, path: &Path) -> Option<&PredictResult> {
        match self {
            PredictionView::Ready { path: p, result } if p == path => Some(result),
            _ => None,
        }
    }
}

/// Everything a prediction depends on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    session: u64,
    suspend: u64,
    thread: Option<i64>,
    frame: i64,
    line: u32,
    path: PathBuf,
    document: Option<u64>,
    revision: u64,
    provider: ProviderId,
    /// Hash of the observed locals used.
    locals: u64,
    build: BuildFacts,
}

struct Job {
    key: Key,
    cancel: CancelToken,
    results: mpsc::Receiver<Result<PredictResult, String>>,
}

struct Queued {
    key: Key,
    provider: Arc<dyn LanguageProvider>,
    input: PredictInput,
    check: SourceCheck,
}

/// How the worker checks the file before predicting.
#[derive(Clone)]
pub(crate) struct SourceCheck {
    /// Content hashes taken at launch (shared with the hashing thread).
    pub(crate) hashes: Arc<Mutex<super::debug::Evidence>>,
    /// Build time of a compiled program.
    pub(crate) built: Option<SystemTime>,
}

pub(crate) struct PredictionState {
    limits: PredictLimits,
    view: PredictionView,
    current: Option<Key>,
    running: Option<Job>,
    queued: Option<Queued>,
    cache: VecDeque<(Key, Arc<PredictResult>)>,
    /// Worker threads started (for tests).
    started: u64,
}

impl std::fmt::Debug for PredictionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PredictionState")
            .field("view", &self.view)
            .field("running", &self.running.is_some())
            .finish()
    }
}

impl PredictionState {
    pub(crate) fn new(limits: PredictLimits) -> Self {
        Self {
            limits,
            view: PredictionView::Hidden,
            current: None,
            running: None,
            queued: None,
            cache: VecDeque::new(),
            started: 0,
        }
    }

    /// Forget the current context: hide at once and cancel the worker.
    pub(crate) fn invalidate(&mut self, view: PredictionView) {
        self.current = None;
        self.queued = None;
        if let Some(job) = &self.running {
            job.cancel.cancel();
        }
        self.view = view;
    }

    pub(crate) fn shutdown(&mut self) {
        self.invalidate(PredictionView::Hidden);
        self.cache.clear();
    }
}

fn hash_of(value: &impl Hash) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Read and check the file, then predict. Runs on the worker thread.
fn work(
    provider: &dyn LanguageProvider,
    mut input: PredictInput,
    check: &SourceCheck,
    cancel: &CancelToken,
) -> Result<PredictResult, String> {
    // Bounded, no link followed, regular files only.
    let bytes = match crate::fsio::read_bounded(&input.path, input.limits.max_source_bytes) {
        Ok((bytes, _)) => bytes,
        Err(crate::fsio::ReadError::TooLarge { .. }) => {
            return Err("the file is too large to analyse".into());
        }
        Err(e) => return Err(format!("source: {e}")),
    };
    {
        let evidence = check.hashes.lock().unwrap_or_else(|p| p.into_inner());
        match evidence.hashes.get(&input.path) {
            Some(hash) if *hash == super::debug::content_hash(&bytes) => {}
            Some(_) => return Err("the file changed after debugging started".into()),
            None => return Err("the file was not part of the program at launch".into()),
        }
    }
    if let Some(built) = check.built
        && std::fs::metadata(&input.path)
            .and_then(|m| m.modified())
            .is_ok_and(|m| m > built)
    {
        return Err("the file changed after the program was built".into());
    }
    let text = String::from_utf8(bytes).map_err(|_| "the file is not UTF-8")?;
    // The checks above stand for the host's "verified source match".
    input.source = Arc::from(text.as_str());
    cancel.check().map_err(|e| e.to_string())?;
    let mut result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        provider.predict(&input, cancel)
    }))
    .map_err(|_| "the prediction provider panicked".to_string())?
    .map_err(|e| e.to_string())?;
    result
        .evidence
        .insert(0, "the source matches what was running".into());
    Ok(result)
}

impl Ide {
    /// What prediction shows for the current stop.
    pub fn prediction(&self) -> &PredictionView {
        &self.prediction.view
    }

    /// Prediction workers started so far (for tests).
    pub fn prediction_runs(&self) -> u64 {
        self.prediction.started
    }

    pub fn prediction_settings(&self) -> &PredictionSettings {
        &self.settings.prediction
    }

    /// Turn prediction on or off for every language without an override.
    pub fn set_prediction_enabled(&mut self, enabled: bool) {
        if self.settings.prediction.enabled != enabled {
            self.settings.prediction.enabled = enabled;
            self.persist_settings();
        }
        self.prediction.invalidate(PredictionView::Hidden);
    }

    /// Override (or with `None`, follow the global setting) for one
    /// language.
    pub fn set_prediction_for_language(&mut self, language: &LanguageId, enabled: Option<bool>) {
        let key = language.as_str().to_owned();
        let changed = match enabled {
            Some(on) => self.settings.prediction.languages.insert(key, on) != Some(on),
            None => self.settings.prediction.languages.remove(&key).is_some(),
        };
        if changed {
            self.persist_settings();
        }
        self.prediction.invalidate(PredictionView::Hidden);
    }

    /// Bring prediction up to date with the debug session. Called from
    /// [`Ide::poll`]; does no I/O and never waits.
    pub(crate) fn prediction_tick(&mut self) -> bool {
        let before = self.prediction.view.clone();
        self.collect_prediction();
        match self.prediction_context() {
            Ok(Some((key, provider, input, check))) => {
                if self.prediction.current.as_ref() != Some(&key) {
                    self.prediction.invalidate(PredictionView::Waiting);
                    if let Some((_, result)) = self.prediction.cache.iter().find(|(k, _)| *k == key)
                    {
                        self.prediction.view = PredictionView::Ready {
                            path: key.path.clone(),
                            result: Arc::clone(result),
                        };
                    } else {
                        self.prediction.queued = Some(Queued {
                            key: key.clone(),
                            provider,
                            input,
                            check,
                        });
                    }
                    self.prediction.current = Some(key);
                }
            }
            Ok(None) => {}
            Err(view) => {
                if self.prediction.current.is_some() || self.prediction.view != view {
                    self.prediction.invalidate(view);
                }
            }
        }
        self.start_prediction();
        self.prediction.view != before
    }

    /// Take a finished result; keep it only if its context is current.
    fn collect_prediction(&mut self) {
        let Some(job) = &self.prediction.running else {
            return;
        };
        let outcome = match job.results.try_recv() {
            Ok(outcome) => outcome,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("the prediction stopped".into()),
        };
        let job = self.prediction.running.take().expect("checked");
        if job.cancel.is_cancelled() || self.prediction.current.as_ref() != Some(&job.key) {
            return;
        }
        match outcome {
            Ok(result) => {
                let result = Arc::new(result);
                self.prediction
                    .cache
                    .push_back((job.key.clone(), Arc::clone(&result)));
                while self.prediction.cache.len() > CACHE_ENTRIES {
                    self.prediction.cache.pop_front();
                }
                self.prediction.view = PredictionView::Ready {
                    path: job.key.path,
                    result,
                };
            }
            Err(why) => self.prediction.view = PredictionView::Unavailable(why),
        }
    }

    fn start_prediction(&mut self) {
        if self.prediction.running.is_some() {
            return;
        }
        let Some(queued) = self.prediction.queued.take() else {
            return;
        };
        let cancel = CancelToken::new();
        let (sender, results) = mpsc::sync_channel(1);
        let waker = Arc::clone(&self.waker);
        let worker_cancel = cancel.clone();
        let Queued {
            key,
            provider,
            input,
            check,
        } = queued;
        let spawned = std::thread::Builder::new()
            .name("prediction".into())
            .spawn(move || {
                let outcome = work(provider.as_ref(), input, &check, &worker_cancel);
                let _ = sender.send(outcome);
                waker();
            });
        match spawned {
            Ok(_) => {
                self.prediction.started += 1;
                self.prediction.running = Some(Job {
                    key,
                    cancel,
                    results,
                });
            }
            Err(err) => {
                self.prediction.view =
                    PredictionView::Unavailable(format!("could not start: {err}"));
            }
        }
    }

    /// The current context, or the view to show when there is none to
    /// predict. `Ok(None)`: keep the current state (for example locals
    /// being fetched).
    #[allow(clippy::type_complexity)]
    fn prediction_context(
        &mut self,
    ) -> Result<Option<(Key, Arc<dyn LanguageProvider>, PredictInput, SourceCheck)>, PredictionView>
    {
        let Some(active) = self.debug.active.as_ref() else {
            return Err(PredictionView::Hidden);
        };
        if *active.session.state() != SessionState::Stopped {
            return Err(PredictionView::Hidden);
        }
        let session_id = active.id;
        let adapter_id = active.adapter_id.clone();
        let auto_locals = active.locals_without_side_effects;
        let session = &active.session;
        let Some(frame_id) = session.selected_frame() else {
            return Err(PredictionView::Waiting);
        };
        let Some(frame) = session.frames().iter().find(|f| f.id == frame_id) else {
            return Err(PredictionView::Waiting);
        };
        let Some(path) = frame.path.clone() else {
            return Err(PredictionView::Unavailable(
                "the paused code has no source file".into(),
            ));
        };
        let line = frame.line;
        let language = self.languages.detect(&path).clone();
        if !self.settings.prediction.enabled_for(language.id.as_str()) {
            return Err(PredictionView::Off);
        }
        let Some(provider_id) = language.providers.get(ProviderRole::Prediction).cloned() else {
            return Err(PredictionView::Unavailable(format!(
                "no prediction for {}",
                language.name
            )));
        };
        let Some(provider) = self.providers.get(&provider_id).cloned() else {
            return Err(PredictionView::Unavailable(format!(
                "prediction provider `{provider_id}` is not available"
            )));
        };
        // The frame's locals scope.
        let Some(scope) = session
            .scopes()
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case("locals"))
            .or_else(|| session.scopes().iter().find(|s| !s.expensive))
            .cloned()
        else {
            return Err(PredictionView::Waiting);
        };
        match session.children(scope.reference) {
            Some(Children::Loaded { .. }) => {}
            Some(Children::Failed(why)) => {
                return Err(PredictionView::Unavailable(format!("locals: {why}")));
            }
            Some(Children::Loading) => return Ok(None),
            None if auto_locals && !scope.expensive => {
                // Listing locals runs no program code with this adapter.
                let reference = scope.reference;
                if let Some(active) = self.debug.active.as_mut() {
                    let _ = active.session.expand(reference);
                }
                return Err(PredictionView::Waiting);
            }
            None => {
                return Err(PredictionView::Unavailable(format!(
                    "Open {} in the Debug panel to predict: listing them with this debugger can run the program's code.",
                    scope.name
                )));
            }
        }
        let (document, revision) = match self.documents.iter().find(|(_, d)| d.path == path) {
            Some((_, d)) if d.is_dirty() => {
                return Err(PredictionView::Unavailable(
                    "the file has unsaved edits, so it may not be the code that runs".into(),
                ));
            }
            Some((id, d)) => (Some(id.0), d.revision().0),
            None => (None, 0),
        };
        {
            let evidence = active_evidence(self);
            if !evidence.lock().unwrap_or_else(|p| p.into_inner()).done {
                // The hashing thread wakes the UI when it finishes.
                return Err(PredictionView::Waiting);
            }
        }
        let snapshot = self
            .debug
            .active
            .as_ref()
            .and_then(|a| a.session.snapshot())
            .ok_or(PredictionView::Hidden)?;
        let mut locals = Vec::new();
        let mut opaque = Vec::new();
        for value in snapshot.values.iter().filter(|v| {
            v.provenance.frame == frame_id
                && v.provenance.scope == scope.name
                && v.provenance.path == v.name
        }) {
            if !value.safe_inspection {
                opaque.push(OpaqueLocal {
                    name: value.name.clone(),
                    why: "reading it could run program code".into(),
                });
                continue;
            }
            match provider.prediction_value(&adapter_id, value.type_name.as_deref(), &value.value) {
                Ok(v) => locals.push(Local {
                    name: value.name.clone(),
                    value: v,
                    origin: format!("{}.{}", scope.name, value.name),
                }),
                Err(why) => opaque.push(OpaqueLocal {
                    name: value.name.clone(),
                    why,
                }),
            }
        }
        let build = BuildFacts::default();
        let key = Key {
            session: session_id,
            suspend: snapshot.suspend,
            thread: snapshot.thread,
            frame: frame_id,
            line,
            path: path.clone(),
            document,
            revision,
            provider: provider_id,
            locals: hash_of(&(
                locals
                    .iter()
                    .map(|l| (&l.name, l.value))
                    .collect::<Vec<_>>(),
                opaque.iter().map(|o| (&o.name, &o.why)).collect::<Vec<_>>(),
            )),
            build,
        };
        let input = PredictInput {
            session: session_id,
            suspend: snapshot.suspend,
            thread: snapshot.thread,
            frame: frame_id,
            document,
            revision,
            path,
            source: Arc::from(""),
            line,
            locals,
            opaque,
            build,
            limits: self.prediction.limits,
        };
        let active = self.debug.active.as_ref().expect("checked");
        let check = SourceCheck {
            hashes: Arc::clone(&active.evidence),
            built: active.built,
        };
        Ok(Some((key, provider, input, check)))
    }
}

fn active_evidence(ide: &Ide) -> Arc<Mutex<super::debug::Evidence>> {
    Arc::clone(&ide.debug.active.as_ref().expect("checked").evidence)
}
