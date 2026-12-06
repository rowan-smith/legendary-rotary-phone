//! Workspace trust and permissions.
//!
//! An untrusted (restricted) workspace is fully editable as text, but
//! nothing it controls is executed: no language servers (rust-analyzer, for
//! example, runs build scripts and procedural macros), and no workspace
//! tasks or extensions. Separately, a folder can be denied *external
//! sharing*, which blocks sending its content to AI providers.
//!
//! Decisions are made per canonical folder by the user and stored in the
//! user's config directory, never in the workspace. For each permission the
//! nearest folder with an explicit decision wins, so a restricted child
//! overrides a trusted parent. Storage that cannot be read fails restricted
//! and refuses new grants.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{ConfigError, write_config_file};

/// Version written by this build.
const FORMAT_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustState {
    Trusted,
    Restricted,
}

impl TrustState {
    pub fn is_trusted(self) -> bool {
        self == TrustState::Trusted
    }
}

/// Independent permissions a folder can be given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Permission {
    /// Run code the workspace controls: language servers, build scripts,
    /// tasks, debug adapters, terminals. Default: denied.
    WorkspaceExecution,
    /// Send workspace content to external services (AI providers). Every
    /// request is still previewed. Default: allowed.
    ExternalSharing,
}

impl Permission {
    fn default_decision(self) -> Decision {
        match self {
            Permission::WorkspaceExecution => Decision::Denied,
            Permission::ExternalSharing => Decision::Granted,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Permission::WorkspaceExecution => "running workspace code",
            Permission::ExternalSharing => "sharing with external services",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Granted,
    Denied,
}

/// Where a resolved decision came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionSource {
    /// Set on this exact folder.
    Explicit,
    /// Set on an enclosing folder.
    Inherited(PathBuf),
    /// No decision anywhere above; the permission's default applies.
    Default,
    /// Trust storage is unreadable; everything fails closed.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub decision: Decision,
    pub source: DecisionSource,
}

impl Resolved {
    pub fn is_granted(&self) -> bool {
        self.decision == Decision::Granted
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Entry {
    execution: Option<Decision>,
    sharing: Option<Decision>,
}

impl Entry {
    fn get(&self, permission: Permission) -> Option<Decision> {
        match permission {
            Permission::WorkspaceExecution => self.execution,
            Permission::ExternalSharing => self.sharing,
        }
    }

    fn set(&mut self, permission: Permission, decision: Decision) {
        match permission {
            Permission::WorkspaceExecution => self.execution = Some(decision),
            Permission::ExternalSharing => self.sharing = Some(decision),
        }
    }
}

/// On-disk format. Version 1 had only `trusted = [paths]`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trusted: Option<Vec<PathBuf>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<FolderEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderEntry {
    path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution: Option<Decision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sharing: Option<Decision>,
}

#[derive(Debug)]
pub struct TrustStore {
    path: PathBuf,
    decisions: BTreeMap<PathBuf, Entry>,
    /// Why the store cannot be used, if it failed to load.
    unavailable: Option<String>,
    /// Loaded from version 1; rewritten in version 2 on the next change.
    migrated: bool,
}

/// Whether the nearest existing ancestor of `path` is something other
/// than a folder, so the file can never be created there.
fn parent_is_blocked(path: &Path) -> bool {
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            return false;
        }
        match fs::metadata(ancestor) {
            Ok(meta) => return !meta.is_dir(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return true,
        }
    }
    false
}

/// Decisions for one permission around one workspace root; see
/// [`TrustStore::scope_check`]. The nearest explicit decision applies to a
/// path. Work that runs at a folder (a language server, a task, a debugger
/// or a terminal) can reach everything below it, so it is also refused when
/// a folder below it is explicitly denied: tools are not sandboxed, and a
/// build at a parent can run a restricted child's code.
#[derive(Debug, Clone)]
pub struct ScopeCheck {
    root: PathBuf,
    permission: Permission,
    decisions: Vec<(PathBuf, Decision)>,
    unavailable: bool,
}

impl ScopeCheck {
    fn decision(&self, path: &Path) -> Decision {
        path.ancestors()
            .find_map(|a| self.decisions.iter().find(|(p, _)| p == a).map(|(_, d)| *d))
            .unwrap_or_else(|| self.permission.default_decision())
    }

    fn denied(&self, what: &str) -> String {
        match self.permission {
            Permission::WorkspaceExecution => {
                format!("{what} is restricted; trust it to run its tools")
            }
            Permission::ExternalSharing => {
                format!("sharing {what} with external services is turned off")
            }
        }
    }

    /// Whether content at `path` (a file or folder inside the root) may be
    /// used under this permission: the root and the nearest decision for
    /// `path` both allow it.
    pub fn allows_path(&self, path: &Path) -> Result<(), String> {
        if self.unavailable {
            return Err(self.denied("this folder"));
        }
        if !path.starts_with(&self.root) {
            return Err(format!("{} is outside the open folder", path.display()));
        }
        if self.decision(&self.root) != Decision::Granted {
            return Err(self.denied("this folder"));
        }
        if self.decision(path) != Decision::Granted {
            return Err(self.denied(&path.display().to_string()));
        }
        Ok(())
    }

    /// Whether work may run (or read) at folder `scope`: as
    /// [`ScopeCheck::allows_path`], and no folder below `scope` is
    /// explicitly denied.
    pub fn allows_scope(&self, scope: &Path) -> Result<(), String> {
        self.allows_path(scope)?;
        if let Some((nested, _)) = self
            .decisions
            .iter()
            .find(|(p, d)| *d == Decision::Denied && p.starts_with(scope) && p.as_path() != scope)
        {
            return Err(format!(
                "{} inside {} is restricted, and tools started at {} could reach it; \
                 open or trust that folder separately",
                nested.display(),
                scope.display(),
                scope.display()
            ));
        }
        Ok(())
    }
}

impl TrustStore {
    /// Load the store. A missing file means no decisions; an unreadable,
    /// invalid or newer-format file is an error, and callers should use
    /// [`TrustStore::unavailable`].
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            // Missing is a fresh start, unless a parent is not a folder
            // (Windows reports that as "not found"; Unix as ENOTDIR): then
            // the location is unusable and must fail closed.
            Err(err) if err.kind() == io::ErrorKind::NotFound && !parent_is_blocked(path) => {
                return Ok(Self::with(path, BTreeMap::new(), false));
            }
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let parse_err = |message: String| ConfigError::Parse {
            path: path.to_path_buf(),
            message,
        };
        let file: TrustFile = toml::from_str(&text).map_err(|err| parse_err(err.to_string()))?;
        match (file.version, file.trusted) {
            (None, trusted) if file.folders.is_empty() => {
                // Version 1: every listed folder was granted execution.
                let decisions = trusted
                    .unwrap_or_default()
                    .into_iter()
                    .map(|path| {
                        (
                            path,
                            Entry {
                                execution: Some(Decision::Granted),
                                sharing: None,
                            },
                        )
                    })
                    .collect();
                Ok(Self::with(path, decisions, true))
            }
            (Some(FORMAT_VERSION), None) => {
                let mut decisions = BTreeMap::new();
                for folder in file.folders {
                    if !folder.path.is_absolute() {
                        return Err(parse_err(format!(
                            "folder {} is not an absolute path",
                            folder.path.display()
                        )));
                    }
                    let entry = Entry {
                        execution: folder.execution,
                        sharing: folder.sharing,
                    };
                    decisions.insert(folder.path, entry);
                }
                Ok(Self::with(path, decisions, false))
            }
            (Some(version), _) if version > FORMAT_VERSION => Err(parse_err(format!(
                "written by a newer version (format {version}); this build understands {FORMAT_VERSION}"
            ))),
            _ => Err(parse_err("unrecognised trust file format".into())),
        }
    }

    fn with(path: &Path, decisions: BTreeMap<PathBuf, Entry>, migrated: bool) -> Self {
        Self {
            path: path.to_path_buf(),
            decisions,
            unavailable: None,
            migrated,
        }
    }

    /// A store for storage that failed to load: every folder is restricted,
    /// sharing is denied, and grants are refused so the broken file is
    /// never overwritten.
    pub fn unavailable(path: &Path, reason: String) -> Self {
        Self {
            path: path.to_path_buf(),
            decisions: BTreeMap::new(),
            unavailable: Some(reason),
            migrated: false,
        }
    }

    /// Why the store is unusable, if it is.
    pub fn unavailable_reason(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }

    /// Whether the file was migrated from the old format and not yet
    /// rewritten.
    pub fn is_migrated(&self) -> bool {
        self.migrated
    }

    /// Resolve `permission` for `root`, which must be canonical.
    pub fn resolve(&self, root: &Path, permission: Permission) -> Resolved {
        if self.unavailable.is_some() {
            return Resolved {
                decision: Decision::Denied,
                source: DecisionSource::Unavailable,
            };
        }
        for ancestor in root.ancestors() {
            if let Some(decision) = self.decisions.get(ancestor).and_then(|e| e.get(permission)) {
                let source = if ancestor == root {
                    DecisionSource::Explicit
                } else {
                    DecisionSource::Inherited(ancestor.to_path_buf())
                };
                return Resolved { decision, source };
            }
        }
        Resolved {
            decision: permission.default_decision(),
            source: DecisionSource::Default,
        }
    }

    /// A snapshot of the decisions that matter for work in `root`, to
    /// check the actual scope of that work (service root, task working
    /// folder, program, shared file) on any thread.
    pub fn scope_check(&self, root: &Path, permission: Permission) -> ScopeCheck {
        let decisions = self
            .decisions
            .iter()
            .filter(|(path, _)| root.starts_with(path) || path.starts_with(root))
            .filter_map(|(path, entry)| entry.get(permission).map(|d| (path.clone(), d)))
            .collect();
        ScopeCheck {
            root: root.to_path_buf(),
            permission,
            decisions,
            unavailable: self.unavailable.is_some(),
        }
    }

    /// Execution trust for `root`, which must be canonical.
    pub fn state(&self, root: &Path) -> TrustState {
        if self
            .resolve(root, Permission::WorkspaceExecution)
            .is_granted()
        {
            TrustState::Trusted
        } else {
            TrustState::Restricted
        }
    }

    /// Grant `permission` for exactly `root`. Persisted first: if the
    /// decision cannot be saved, nothing is granted. The file is re-read
    /// under a lock and only this decision changed, so decisions another
    /// running instance saved meanwhile (including revocations) are kept,
    /// never overwritten with this instance's older view.
    pub fn grant(&mut self, root: &Path, permission: Permission) -> Result<(), ConfigError> {
        if let Some(reason) = &self.unavailable {
            return Err(ConfigError::Parse {
                path: self.path.clone(),
                message: format!("{reason}; fix or remove it before granting trust"),
            });
        }
        let _lock = self.lock()?;
        let mut next = Self::load(&self.path)?.decisions;
        // Denials in effect here (even unsaved ones) are never undone by
        // granting something else.
        self.keep_denials(&mut next);
        next.entry(root.to_path_buf())
            .or_default()
            .set(permission, Decision::Granted);
        self.persist(&next)?;
        self.decisions = next;
        self.migrated = false;
        Ok(())
    }

    /// Deny `permission` for exactly `root`. Takes effect immediately even
    /// if it cannot be saved; the error says the decision will not survive
    /// a restart. Merged with the file like [`TrustStore::grant`].
    pub fn deny(&mut self, root: &Path, permission: Permission) -> Result<(), ConfigError> {
        self.decisions
            .entry(root.to_path_buf())
            .or_default()
            .set(permission, Decision::Denied);
        if self.unavailable.is_some() {
            return Ok(()); // already fails closed; never overwrite the file
        }
        let _lock = self.lock()?;
        // An unreadable file is left untouched for the user to inspect.
        let mut next = Self::load(&self.path)?.decisions;
        next.entry(root.to_path_buf())
            .or_default()
            .set(permission, Decision::Denied);
        self.persist(&next)?;
        // Adopt what other instances saved, keeping every denial in effect
        // here (whatever the file says).
        self.keep_denials(&mut next);
        self.decisions = next;
        self.migrated = false;
        Ok(())
    }

    /// Re-read decisions saved by other instances (when a folder is
    /// opened). An unreadable file makes the store unavailable: every
    /// folder restricted, sharing off.
    pub fn refresh(&mut self) {
        if self.unavailable.is_some() {
            return;
        }
        let loaded = self.lock().and_then(|_lock| Self::load(&self.path));
        match loaded {
            Ok(fresh) => {
                let mut next = fresh.decisions;
                self.keep_denials(&mut next);
                self.decisions = next;
                self.migrated = fresh.migrated;
            }
            Err(err) => *self = Self::unavailable(&self.path, err.to_string()),
        }
    }

    /// Copy every denial in effect in this instance into `next`.
    fn keep_denials(&self, next: &mut BTreeMap<PathBuf, Entry>) {
        for (path, entry) in &self.decisions {
            for p in [Permission::WorkspaceExecution, Permission::ExternalSharing] {
                if entry.get(p) == Some(Decision::Denied) {
                    next.entry(path.clone())
                        .or_default()
                        .set(p, Decision::Denied);
                }
            }
        }
    }

    /// Exclusive lock serialising read-modify-write of the file between
    /// instances (held briefly; released when dropped).
    fn lock(&self) -> Result<fs::File, ConfigError> {
        let lock_path = self.path.with_extension("lock");
        let write_err = |source| ConfigError::Write {
            path: lock_path.clone(),
            source,
        };
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent).map_err(write_err)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(write_err)?;
        file.lock().map_err(write_err)?;
        Ok(file)
    }

    fn persist(&self, decisions: &BTreeMap<PathBuf, Entry>) -> Result<(), ConfigError> {
        let file = TrustFile {
            version: Some(FORMAT_VERSION),
            trusted: None,
            folders: decisions
                .iter()
                .filter(|(_, e)| **e != Entry::default())
                .map(|(path, entry)| FolderEntry {
                    path: path.clone(),
                    execution: entry.execution,
                    sharing: entry.sharing,
                })
                .collect(),
        };
        let text = toml::to_string_pretty(&file).map_err(|err| ConfigError::Parse {
            path: self.path.clone(),
            message: err.to_string(),
        })?;
        write_config_file(&self.path, &text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXEC: Permission = Permission::WorkspaceExecution;
    const SHARE: Permission = Permission::ExternalSharing;

    #[test]
    fn grants_persist_and_are_inherited_by_subfolders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.toml");
        let mut store = TrustStore::load(&path).unwrap();
        let projects = dir.path().join("projects");
        let root = &projects.join("app");
        assert_eq!(store.state(root), TrustState::Restricted);
        store.grant(root, EXEC).unwrap();
        let reloaded = TrustStore::load(&path).unwrap();
        assert_eq!(reloaded.state(root), TrustState::Trusted);
        assert_eq!(
            reloaded.resolve(&root.join("crates/x"), EXEC).source,
            DecisionSource::Inherited(root.to_path_buf())
        );
        assert_eq!(reloaded.state(&projects), TrustState::Restricted);
    }

    #[test]
    fn nearest_explicit_decision_wins_and_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.toml");
        let mut store = TrustStore::load(&path).unwrap();
        let parent = &dir.path().join("work");
        let child = &parent.join("vendor");
        let sibling = &parent.join("app");
        store.grant(parent, EXEC).unwrap();
        store.deny(child, EXEC).unwrap();
        let store = TrustStore::load(&path).unwrap();
        assert_eq!(store.state(child), TrustState::Restricted);
        assert_eq!(store.state(&child.join("deep")), TrustState::Restricted);
        assert_eq!(
            store.state(sibling),
            TrustState::Trusted,
            "sibling unaffected"
        );
        assert_eq!(store.resolve(child, EXEC).source, DecisionSource::Explicit);

        // Explicit regrant of the child.
        let mut store = store;
        store.grant(child, EXEC).unwrap();
        assert_eq!(
            TrustStore::load(&path).unwrap().state(child),
            TrustState::Trusted
        );
    }

    #[test]
    fn permissions_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TrustStore::load(&dir.path().join("t.toml")).unwrap();
        // Absolute on every platform (`/p` is not absolute on Windows).
        let root = &dir.path().join("p");
        assert!(store.resolve(root, SHARE).is_granted(), "sharing default");
        store.deny(root, SHARE).unwrap();
        store.grant(root, EXEC).unwrap();
        assert!(!store.resolve(root, SHARE).is_granted());
        assert!(store.resolve(root, EXEC).is_granted());
    }

    #[test]
    fn version_one_files_are_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.toml");
        let old = dir.path().join("old");
        let sub = old.join("sub");
        let v1 = toml::to_string(&TrustFile {
            trusted: Some(vec![old.clone()]),
            ..TrustFile::default()
        })
        .unwrap();
        assert!(v1.starts_with("trusted = ["), "{v1}");
        fs::write(&path, v1).unwrap();
        let mut store = TrustStore::load(&path).unwrap();
        assert!(store.is_migrated());
        assert_eq!(store.state(&sub), TrustState::Trusted);
        store.deny(&sub, EXEC).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("version = 2"), "{text}");
        let store = TrustStore::load(&path).unwrap();
        assert!(!store.is_migrated());
        assert_eq!(store.state(&old), TrustState::Trusted);
        assert_eq!(store.state(&sub), TrustState::Restricted);
    }

    #[test]
    fn corrupt_newer_or_relative_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.toml");
        for text in [
            "trusted = 5",
            "version = 3\n",
            "version = 2\n[[folders]]\npath = \"relative\"\nexecution = \"granted\"\n",
            "version = 2\ntrusted = []\n",
            "version = 2\n[[folders]]\npath = \"/x\"\nexecution = \"maybe\"\n",
            "version = 2\n[[folders]]\npath = \"/x\"\nexecute = \"granted\"\n",
        ] {
            fs::write(&path, text).unwrap();
            assert!(TrustStore::load(&path).is_err(), "{text}");
        }
    }

    #[test]
    fn unavailable_store_fails_closed_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.toml");
        fs::write(&path, "garbage = [").unwrap();
        let mut store = TrustStore::unavailable(&path, "unreadable".into());
        let root = &dir.path().join("p");
        assert_eq!(store.state(root), TrustState::Restricted);
        assert!(!store.resolve(root, SHARE).is_granted());
        assert!(store.grant(root, EXEC).is_err());
        assert_eq!(store.state(root), TrustState::Restricted);
        store.deny(root, EXEC).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "garbage = [");
    }

    #[test]
    fn write_failure_never_grants_but_still_revokes() {
        let dir = tempfile::tempdir().unwrap();
        // The config "directory" is a file, so writes fail.
        let blocker = dir.path().join("config");
        fs::write(&blocker, "").unwrap();
        assert!(
            TrustStore::load(&blocker.join("trust.toml")).is_err(),
            "unreadable location fails to load"
        );
        let mut store = TrustStore::load(&dir.path().join("fresh.toml")).unwrap();
        store.path = blocker.join("trust.toml");
        let root = &dir.path().join("p");
        assert!(store.grant(root, EXEC).is_err());
        assert_eq!(store.state(root), TrustState::Restricted, "not trusted");

        let ok_path = dir.path().join("trust.toml");
        let mut store = TrustStore::load(&ok_path).unwrap();
        store.grant(root, EXEC).unwrap();
        store.path = blocker.join("trust.toml");
        assert!(store.deny(root, EXEC).is_err(), "failure is reported");
        assert_eq!(store.state(root), TrustState::Restricted, "revoked anyway");
    }

    #[test]
    fn another_instances_revocation_is_never_undone() {
        // Two instances load the same file. One revokes; the other, still
        // holding the old grant in memory, then grants something else.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.toml");
        let x = dir.path().join("x");
        let y = dir.path().join("y");
        let mut first = TrustStore::load(&path).unwrap();
        first.grant(&x, EXEC).unwrap();
        let mut second = TrustStore::load(&path).unwrap();
        assert!(second.resolve(&x, EXEC).is_granted());
        first.deny(&x, EXEC).unwrap();
        second.grant(&y, EXEC).unwrap();
        let reloaded = TrustStore::load(&path).unwrap();
        assert!(
            !reloaded.resolve(&x, EXEC).is_granted(),
            "silently re-granted"
        );
        assert!(reloaded.resolve(&y, EXEC).is_granted());
        // The second instance adopted the revocation as well.
        assert!(!second.resolve(&x, EXEC).is_granted());
        // And a refresh picks up decisions saved elsewhere.
        first.refresh();
        assert!(first.resolve(&y, EXEC).is_granted());
    }

    #[test]
    fn an_unsaved_denial_is_not_undone_by_a_later_grant() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.toml");
        let x = dir.path().join("x");
        let y = dir.path().join("y");
        let mut store = TrustStore::load(&path).unwrap();
        store.grant(&x, EXEC).unwrap();
        // Another program grants x in the file behind this instance's back
        // after this instance denied it without being able to save.
        store
            .decisions
            .entry(x.clone())
            .or_default()
            .set(EXEC, Decision::Denied);
        store.grant(&y, EXEC).unwrap();
        assert!(!store.resolve(&x, EXEC).is_granted());
        assert!(
            !TrustStore::load(&path)
                .unwrap()
                .resolve(&x, EXEC)
                .is_granted()
        );
    }
}
