//! Workspace-anchored, bounded reads and traversal.
//!
//! Used wherever file content is shared (AI context, agent tools) or
//! searched in bulk (Find in Files, quick open). Manual opening of a file
//! the user picked is deliberately not routed through here: the user may
//! open any document they can read.
//!
//! Guarantees (see `docs/docs/architecture/security.md`):
//! - Paths are resolved lexically relative to the workspace root; `..`,
//!   absolute paths outside the root and prefixes are refused.
//! - No component is followed through a symbolic link or reparse point,
//!   including parent folders. On Unix every component is opened relative
//!   to the already opened parent directory (`openat` with `O_NOFOLLOW`),
//!   so swapping a parent for a link after it was checked has no effect.
//!   On other platforms each component is checked before and after the
//!   read; a swap that is undone between the two checks is a documented
//!   residual race.
//! - Only regular files are read. Special files are refused before
//!   opening where the platform allows, and opened non-blocking otherwise.
//! - At most `limit` bytes are read, whatever the metadata says, and a
//!   file that changes during the read is refused.
//! - Traversal is bounded by entries visited (including folders and
//!   skipped entries), depth and per-folder entries, and checks
//!   cancellation for every entry.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use crate::fsio;

/// Why a workspace read or listing was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum AccessError {
    #[error("outside the workspace")]
    Outside,
    #[error("a symbolic link or reparse point is not followed")]
    Link,
    #[error("not a regular file ({0})")]
    NotRegular(&'static str),
    #[error("does not exist")]
    NotFound,
    #[error("larger than the {limit} byte limit")]
    TooLarge { limit: usize },
    #[error("changed while it was being read")]
    Changed,
    #[error("permission denied")]
    PermissionDenied,
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Io(String),
}

impl From<io::Error> for AccessError {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::NotFound => Self::NotFound,
            io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            _ => Self::Io(err.to_string()),
        }
    }
}

/// A workspace-relative path made only of normal components.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RelPath(Vec<OsString>);

impl RelPath {
    /// Forward-slash display form, as shown to the user and the model.
    pub(crate) fn display(&self) -> String {
        self.0
            .iter()
            .map(|c| c.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
    }

    pub(crate) fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn file_name(&self) -> Option<&std::ffi::OsStr> {
        self.0.last().map(OsString::as_os_str)
    }

    fn child(&self, name: OsString) -> Self {
        let mut parts = self.0.clone();
        parts.push(name);
        Self(parts)
    }
}

/// What a traversal entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    File,
    Dir,
}

/// Bounds of one traversal. Functional limits, not performance goals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WalkBudget {
    /// Entries looked at, of any kind, including skipped ones.
    pub max_entries: usize,
    /// Folder levels below the start.
    pub max_depth: usize,
    /// Entries kept (and sorted) per folder; the rest are skipped.
    pub max_dir_entries: usize,
}

/// Why a traversal stopped early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WalkStop {
    Entries,
    Depth,
    DirEntries,
    Cancelled,
    /// The visitor asked to stop.
    Visitor,
}

/// What the visitor wants next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Visit {
    Continue,
    /// Do not descend into this folder.
    Skip,
    Stop,
}

/// Test hooks: called at each stage so tests can swap paths at the worst
/// moment. Production code passes [`no_hook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// About to open component `n` (0-based) of the path.
    Component(usize),
    /// The final file was checked and is about to be opened.
    BeforeOpen,
    /// The file is open, its size checked, and it is about to be read.
    AfterOpen,
    /// A folder was listed; its entries are about to be visited.
    Listed,
}

pub(crate) fn no_hook(_: Stage) {}

/// The workspace root, opened once.
#[derive(Debug)]
pub(crate) struct WorkspaceFs {
    root: PathBuf,
    #[cfg(unix)]
    dir: std::os::fd::OwnedFd,
}

impl WorkspaceFs {
    /// Open the canonical workspace root `root`.
    pub(crate) fn open(root: &Path) -> Result<Self, AccessError> {
        imp::open_root(root)
    }

    /// Resolve `path` (absolute inside the root, or relative to it)
    /// lexically. An absolute path that names the root by another
    /// spelling (macOS `/var` for `/private/var`, a Windows short name or
    /// drive form) is matched by canonicalising its ancestors, shortest
    /// first, until one is the root; the rest stays lexical and is opened
    /// without following links.
    pub(crate) fn relative(&self, path: &Path) -> Result<RelPath, AccessError> {
        let relative = if path.is_absolute() {
            match path.strip_prefix(&self.root) {
                Ok(rest) => rest,
                Err(_) => self.strip_root_alias(path)?,
            }
        } else {
            path
        };
        let mut parts = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => parts.push(name.to_os_string()),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(AccessError::Outside);
                }
            }
        }
        Ok(RelPath(parts))
    }

    fn strip_root_alias<'p>(&self, path: &'p Path) -> Result<&'p Path, AccessError> {
        let mut ancestors: Vec<&Path> = path.ancestors().collect();
        ancestors.reverse();
        ancestors
            .into_iter()
            .find(|a| crate::workspace::canonicalize(a).is_ok_and(|c| c == self.root))
            .and_then(|a| path.strip_prefix(a).ok())
            .ok_or(AccessError::Outside)
    }

    /// The absolute path of `rel` under the root (for display and
    /// matching open documents; never reopened by path for reading).
    pub(crate) fn join(&self, rel: &RelPath) -> PathBuf {
        let mut path = self.root.clone();
        path.extend(rel.0.iter());
        path
    }

    /// Read the regular file `rel`, at most `limit` bytes.
    pub(crate) fn read(
        &self,
        rel: &RelPath,
        limit: usize,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, AccessError> {
        self.read_with(rel, limit, cancel, &mut no_hook)
    }

    pub(crate) fn read_with(
        &self,
        rel: &RelPath,
        limit: usize,
        cancel: &dyn Fn() -> bool,
        hook: &mut dyn FnMut(Stage),
    ) -> Result<Vec<u8>, AccessError> {
        if rel.is_root() {
            return Err(AccessError::NotRegular("directory"));
        }
        let file = imp::open_file(self, rel, hook)?;
        let bytes = read_open(&file, limit, cancel, hook)?;
        imp::verify_after_read(self, rel)?;
        Ok(bytes)
    }

    /// Whether `rel` currently names a regular file reachable without
    /// links (`Ok(false)` when it does not exist).
    pub(crate) fn check_file(&self, rel: &RelPath) -> Result<bool, AccessError> {
        match imp::open_file(self, rel, &mut no_hook) {
            Ok(_) => Ok(true),
            Err(AccessError::NotFound) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Depth-first, name-ordered traversal below `start`. Links and
    /// special files are skipped, never followed. `visit` sees each file
    /// and folder with its workspace-relative path.
    pub(crate) fn walk(
        &self,
        start: &RelPath,
        budget: &WalkBudget,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(&RelPath, EntryKind) -> Visit,
    ) -> Result<Option<WalkStop>, AccessError> {
        self.walk_with(start, budget, cancel, visit, &mut no_hook)
    }

    pub(crate) fn walk_with(
        &self,
        start: &RelPath,
        budget: &WalkBudget,
        cancel: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(&RelPath, EntryKind) -> Visit,
        hook: &mut dyn FnMut(Stage),
    ) -> Result<Option<WalkStop>, AccessError> {
        // Pending folders hold their parent's handle and are opened only
        // when visited, so open handles stay bounded by the depth however
        // many sibling folders wait.
        let first = std::rc::Rc::new(imp::open_dir(self, start, hook)?);
        let mut stack = vec![(first, None, start.clone(), 0usize)];
        let mut seen = 0usize;
        let mut stop = None;
        'walk: while let Some((parent, name, path, depth)) = stack.pop() {
            if cancel() {
                return Ok(Some(WalkStop::Cancelled));
            }
            let dir = match name {
                None => parent,
                Some(name) => match imp::open_child_dir(self, &parent, &path, &name) {
                    Ok(handle) => std::rc::Rc::new(handle),
                    Err(_) => continue,
                },
            };
            let mut entries = Vec::new();
            let mut more = false;
            let listed = imp::list(&dir, &mut |name, kind| {
                seen += 1;
                if seen > budget.max_entries {
                    return Err(WalkStop::Entries);
                }
                if cancel() {
                    return Err(WalkStop::Cancelled);
                }
                if let Some(kind) = kind {
                    if entries.len() < budget.max_dir_entries {
                        entries.push((name, kind));
                    } else {
                        more = true;
                    }
                }
                Ok(())
            });
            hook(Stage::Listed);
            match listed {
                Ok(()) => {}
                Err(ListStop::Stop(reason)) => {
                    stop = Some(reason);
                    // Entries gathered so far are still visited below.
                }
                Err(ListStop::Io(_)) => continue,
            }
            if more && stop.is_none() {
                stop = Some(WalkStop::DirEntries);
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut subdirs = Vec::new();
            for (name, kind) in entries {
                let child = path.child(name);
                match visit(&child, kind) {
                    Visit::Stop => {
                        stop = Some(WalkStop::Visitor);
                        break 'walk;
                    }
                    Visit::Skip => {}
                    Visit::Continue if kind == EntryKind::Dir => {
                        if depth + 1 >= budget.max_depth {
                            stop.get_or_insert(WalkStop::Depth);
                        } else {
                            subdirs.push(child);
                        }
                    }
                    Visit::Continue => {}
                }
                if cancel() {
                    return Ok(Some(WalkStop::Cancelled));
                }
            }
            if matches!(
                stop,
                Some(WalkStop::Entries | WalkStop::Cancelled | WalkStop::Visitor)
            ) {
                break;
            }
            // Children are opened relative to this folder's handle when
            // popped. The stack is LIFO: pushing in reverse visits them in
            // name order.
            for child in subdirs.into_iter().rev() {
                let name = child.file_name().map(std::ffi::OsStr::to_os_string);
                let Some(name) = name else { continue };
                stack.push((std::rc::Rc::clone(&dir), Some(name), child, depth + 1));
            }
        }
        Ok(stop)
    }
}

enum ListStop {
    Stop(WalkStop),
    #[allow(dead_code)]
    Io(io::Error),
}

/// Read an open regular file: at most `limit` bytes, checking that its
/// size and timestamps did not change while reading.
fn read_open(
    file: &File,
    limit: usize,
    cancel: &dyn Fn() -> bool,
    hook: &mut dyn FnMut(Stage),
) -> Result<Vec<u8>, AccessError> {
    let before = file.metadata()?;
    if !before.is_file() {
        return Err(AccessError::NotRegular(kind_name(&before)));
    }
    let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
    if before.len() > limit_u64 {
        return Err(AccessError::TooLarge { limit });
    }
    hook(Stage::AfterOpen);
    let capacity = usize::try_from(before.len()).unwrap_or(limit).min(limit);
    let mut bytes = Vec::with_capacity(capacity);
    let mut reader = file.take(limit_u64.saturating_add(1));
    let mut chunk = [0u8; 64 * 1024];
    loop {
        if cancel() {
            return Err(AccessError::Cancelled);
        }
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        if bytes.len() + n > limit {
            return Err(AccessError::TooLarge { limit });
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
    let after = file.metadata()?;
    if bytes.len() as u64 != after.len()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
        || fsio::status_changed(&before) != fsio::status_changed(&after)
    {
        return Err(AccessError::Changed);
    }
    Ok(bytes)
}

fn kind_name(meta: &std::fs::Metadata) -> &'static str {
    let file_type = meta.file_type();
    if file_type.is_dir() {
        return "directory";
    }
    if file_type.is_symlink() {
        return "link";
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if file_type.is_fifo() {
            return "named pipe";
        }
        if file_type.is_socket() {
            return "socket";
        }
        if file_type.is_char_device() || file_type.is_block_device() {
            return "device";
        }
    }
    "special file"
}

#[cfg(unix)]
mod imp {
    //! Handle-anchored: every component is opened relative to its parent's
    //! open directory handle without following links.

    use std::ffi::OsString;
    use std::fs::File;
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::ffi::OsStringExt;
    use std::path::Path;

    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;

    use super::{AccessError, EntryKind, ListStop, RelPath, Stage, WalkStop, WorkspaceFs};

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    // NONBLOCK: a FIFO swapped in after the check must not block the open.
    const FILE_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK)
        .union(OFlags::CLOEXEC)
        .union(OFlags::NOCTTY);

    pub(super) fn open_root(root: &Path) -> Result<WorkspaceFs, AccessError> {
        let fd = rustix::fs::open(root, DIR_FLAGS, Mode::empty()).map_err(|e| map(e, None))?;
        // The root path itself must still be what was opened.
        let at_path = rustix::fs::lstat(root).map_err(|e| map(e, None))?;
        let opened = rustix::fs::fstat(&fd).map_err(|e| map(e, None))?;
        if (at_path.st_dev, at_path.st_ino) != (opened.st_dev, opened.st_ino) {
            return Err(AccessError::Changed);
        }
        Ok(WorkspaceFs {
            root: root.to_path_buf(),
            dir: fd,
        })
    }

    /// Classify an `openat` failure, looking at the entry when the error
    /// alone is ambiguous (`ENOTDIR` for a link opened as a folder).
    fn map(err: Errno, at: Option<(&OwnedFd, &OsString)>) -> AccessError {
        match err {
            Errno::LOOP | Errno::MLINK => AccessError::Link,
            Errno::NOTDIR => match at.map(|(dir, name)| kind_at(dir, name)) {
                Some(Ok(Some(EntryKind::File))) => AccessError::NotRegular("file"),
                Some(Ok(None)) | Some(Err(_)) | None => AccessError::Link,
                Some(Ok(Some(EntryKind::Dir))) => AccessError::Changed,
            },
            Errno::NOENT => AccessError::NotFound,
            Errno::ACCESS | Errno::PERM => AccessError::PermissionDenied,
            other => AccessError::Io(std::io::Error::from(other).to_string()),
        }
    }

    /// The kind of `name` in `dir` without following links: `None` for
    /// links and special files.
    fn kind_at(dir: &OwnedFd, name: &OsString) -> Result<Option<EntryKind>, Errno> {
        let stat = rustix::fs::statat(dir, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => Some(EntryKind::File),
            FileType::Directory => Some(EntryKind::Dir),
            _ => None,
        })
    }

    fn open_dir_at(dir: &OwnedFd, name: &OsString) -> Result<OwnedFd, AccessError> {
        rustix::fs::openat(dir, name.as_os_str(), DIR_FLAGS, Mode::empty())
            .map_err(|e| map(e, Some((dir, name))))
    }

    fn dup(fd: &OwnedFd) -> Result<OwnedFd, AccessError> {
        fd.try_clone().map_err(AccessError::from)
    }

    pub(super) fn open_dir(
        fs: &WorkspaceFs,
        rel: &RelPath,
        hook: &mut dyn FnMut(Stage),
    ) -> Result<OwnedFd, AccessError> {
        let mut dir = dup(&fs.dir)?;
        for (index, name) in rel.0.iter().enumerate() {
            hook(Stage::Component(index));
            dir = open_dir_at(&dir, name)?;
        }
        Ok(dir)
    }

    pub(super) fn open_child_dir(
        _fs: &WorkspaceFs,
        parent: &OwnedFd,
        _child: &RelPath,
        name: &OsString,
    ) -> Result<OwnedFd, AccessError> {
        open_dir_at(parent, name)
    }

    pub(super) fn open_file(
        fs: &WorkspaceFs,
        rel: &RelPath,
        hook: &mut dyn FnMut(Stage),
    ) -> Result<File, AccessError> {
        let (name, parents) = rel
            .0
            .split_last()
            .ok_or(AccessError::NotRegular("directory"))?;
        let parent = open_dir(fs, &RelPath(parents.to_vec()), hook)?;
        hook(Stage::Component(parents.len()));
        // Refuse links and special files before opening them at all.
        match kind_at(&parent, name).map_err(|e| map(e, None))? {
            Some(EntryKind::File) => {}
            Some(EntryKind::Dir) => return Err(AccessError::NotRegular("directory")),
            None => return Err(special_or_link(&parent, name)),
        }
        hook(Stage::BeforeOpen);
        let fd = rustix::fs::openat(&parent, name.as_os_str(), FILE_FLAGS, Mode::empty())
            .map_err(|e| map(e, Some((&parent, name))))?;
        let file = File::from(fd);
        // Swapped for a special file between the check and the open.
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(AccessError::NotRegular(super::kind_name(&meta)));
        }
        Ok(file)
    }

    fn special_or_link(dir: &OwnedFd, name: &OsString) -> AccessError {
        match rustix::fs::statat(dir, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
                FileType::Symlink => AccessError::Link,
                FileType::Fifo => AccessError::NotRegular("named pipe"),
                FileType::Socket => AccessError::NotRegular("socket"),
                FileType::CharacterDevice | FileType::BlockDevice => {
                    AccessError::NotRegular("device")
                }
                _ => AccessError::NotRegular("special file"),
            },
            Err(err) => map(err, None),
        }
    }

    /// Handles already pin every component; nothing to recheck.
    pub(super) fn verify_after_read(_fs: &WorkspaceFs, _rel: &RelPath) -> Result<(), AccessError> {
        Ok(())
    }

    pub(super) fn list(
        dir: &OwnedFd,
        each: &mut dyn FnMut(OsString, Option<EntryKind>) -> Result<(), WalkStop>,
    ) -> Result<(), ListStop> {
        let entries =
            rustix::fs::Dir::read_from(dir.as_fd()).map_err(|e| ListStop::Io(e.into()))?;
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let name = OsString::from_vec(bytes.to_vec());
            let kind = match entry.file_type() {
                FileType::RegularFile => Some(EntryKind::File),
                FileType::Directory => Some(EntryKind::Dir),
                FileType::Unknown => kind_at(dir, &name).ok().flatten(),
                _ => None,
            };
            each(name, kind).map_err(ListStop::Stop)?;
        }
        Ok(())
    }
}

#[cfg(not(unix))]
mod imp {
    //! Path-based: each component is checked for links and reparse points
    //! (Rust reports symbolic links and junctions as links) before the
    //! open and again after the read. A component swapped and restored
    //! between those checks is not detected; this residual race is
    //! documented in the security architecture.

    use std::ffi::OsString;
    use std::fs::{self, File};
    use std::path::PathBuf;

    use super::{AccessError, EntryKind, ListStop, RelPath, Stage, WalkStop, WorkspaceFs};

    pub(super) fn open_root(root: &std::path::Path) -> Result<WorkspaceFs, AccessError> {
        let meta = fs::symlink_metadata(root)?;
        if !meta.is_dir() {
            return Err(AccessError::Link);
        }
        Ok(WorkspaceFs {
            root: root.to_path_buf(),
        })
    }

    fn check_components(fs: &WorkspaceFs, rel: &RelPath, dirs: usize) -> Result<(), AccessError> {
        let mut path = fs.root.clone();
        for name in rel.0.iter().take(dirs) {
            path.push(name);
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                return Err(AccessError::Link);
            }
            if !meta.is_dir() {
                return Err(AccessError::NotRegular("file"));
            }
        }
        Ok(())
    }

    pub(super) fn open_dir(
        fs: &WorkspaceFs,
        rel: &RelPath,
        hook: &mut dyn FnMut(Stage),
    ) -> Result<PathBuf, AccessError> {
        for index in 0..rel.0.len() {
            hook(Stage::Component(index));
        }
        check_components(fs, rel, rel.0.len())?;
        Ok(fs.join(rel))
    }

    pub(super) fn open_child_dir(
        fs: &WorkspaceFs,
        _parent: &PathBuf,
        child: &RelPath,
        _name: &OsString,
    ) -> Result<PathBuf, AccessError> {
        check_components(fs, child, child.0.len())?;
        Ok(fs.join(child))
    }

    pub(super) fn open_file(
        fs: &WorkspaceFs,
        rel: &RelPath,
        hook: &mut dyn FnMut(Stage),
    ) -> Result<File, AccessError> {
        let parents = rel.0.len().saturating_sub(1);
        for index in 0..=parents {
            hook(Stage::Component(index));
        }
        check_components(fs, rel, parents)?;
        let path = fs.join(rel);
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(AccessError::Link);
        }
        if !meta.is_file() {
            return Err(AccessError::NotRegular(super::kind_name(&meta)));
        }
        hook(Stage::BeforeOpen);
        crate::fsio::open_no_follow_file(&path).map_err(|err| match err {
            crate::fsio::ReadError::Symlink => AccessError::Link,
            crate::fsio::ReadError::NotRegular(kind) => AccessError::NotRegular(kind),
            crate::fsio::ReadError::NotFound => AccessError::NotFound,
            crate::fsio::ReadError::PermissionDenied => AccessError::PermissionDenied,
            other => AccessError::Io(other.to_string()),
        })
    }

    pub(super) fn verify_after_read(fs: &WorkspaceFs, rel: &RelPath) -> Result<(), AccessError> {
        check_components(fs, rel, rel.0.len().saturating_sub(1))
            .map_err(|_| AccessError::Changed)?;
        match fs::symlink_metadata(fs.join(rel)) {
            Ok(meta) if meta.is_file() => Ok(()),
            _ => Err(AccessError::Changed),
        }
    }

    pub(super) fn list(
        dir: &PathBuf,
        each: &mut dyn FnMut(OsString, Option<EntryKind>) -> Result<(), WalkStop>,
    ) -> Result<(), ListStop> {
        let entries = fs::read_dir(dir).map_err(ListStop::Io)?;
        for entry in entries {
            let Ok(entry) = entry else { continue };
            // `file_type` does not follow links or junctions.
            let kind = entry.file_type().ok().and_then(|t| {
                if t.is_symlink() {
                    None
                } else if t.is_dir() {
                    Some(EntryKind::Dir)
                } else if t.is_file() {
                    Some(EntryKind::File)
                } else {
                    None
                }
            });
            each(entry.file_name(), kind).map_err(ListStop::Stop)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const LIMIT: usize = 1024;
    const CANARY: &str = "CANARY-outside-secret";

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        outside: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let base = crate::workspace::canonicalize(dir.path()).unwrap();
        let root = base.join("ws");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("src/a.txt"), "inside a").unwrap();
        fs::write(root.join("src/deep/b.txt"), "inside b").unwrap();
        fs::write(outside.join("a.txt"), CANARY).unwrap();
        fs::write(outside.join("b.txt"), CANARY).unwrap();
        fs::create_dir_all(outside.join("deep")).unwrap();
        fs::write(outside.join("deep/b.txt"), CANARY).unwrap();
        Fixture {
            _dir: dir,
            root,
            outside,
        }
    }

    fn never() -> bool {
        false
    }

    fn rel(fs: &WorkspaceFs, path: &str) -> RelPath {
        fs.relative(Path::new(path)).unwrap()
    }

    /// Many sibling folders waiting to be visited do not each hold an
    /// open handle (before 006 every pending folder was opened up front).
    #[cfg(target_os = "linux")]
    #[test]
    fn pending_folders_hold_no_handles() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::workspace::canonicalize(dir.path()).unwrap();
        for n in 0..400 {
            fs::create_dir_all(root.join(format!("d{n:03}/inner"))).unwrap();
        }
        let open = || fs::read_dir("/proc/self/fd").unwrap().count();
        let ws = WorkspaceFs::open(&root).unwrap();
        let baseline = open();
        let mut most = 0;
        let mut dirs = 0;
        let budget = WalkBudget {
            max_entries: 10_000,
            max_depth: 8,
            max_dir_entries: 10_000,
        };
        ws.walk(&RelPath::default(), &budget, &never, &mut |_, kind| {
            if kind == EntryKind::Dir {
                dirs += 1;
                most = most.max(open());
            }
            Visit::Continue
        })
        .unwrap();
        assert_eq!(dirs, 800);
        // Other tests run in parallel and open files too; 400 pending
        // folders would show up as hundreds.
        assert!(
            most.saturating_sub(baseline) < 64,
            "{most} open, baseline {baseline}"
        );
    }

    #[test]
    fn regular_files_are_read_and_paths_stay_lexically_inside() {
        let f = fixture();
        let ws = WorkspaceFs::open(&f.root).unwrap();
        assert_eq!(
            ws.read(&rel(&ws, "src/a.txt"), LIMIT, &never).unwrap(),
            b"inside a"
        );
        assert_eq!(
            ws.read(
                &ws.relative(&f.root.join("src/./deep/b.txt")).unwrap(),
                LIMIT,
                &never
            )
            .unwrap(),
            b"inside b"
        );
        for bad in ["../outside/a.txt", "src/../../outside/a.txt"] {
            assert_eq!(
                ws.relative(Path::new(bad)),
                Err(AccessError::Outside),
                "{bad}"
            );
        }
        assert_eq!(
            ws.relative(&f.outside.join("a.txt")),
            Err(AccessError::Outside)
        );
        assert_eq!(
            ws.read(&rel(&ws, "src"), LIMIT, &never),
            Err(AccessError::NotRegular("directory"))
        );
        assert_eq!(
            ws.read(&rel(&ws, "missing"), LIMIT, &never),
            Err(AccessError::NotFound)
        );
        assert_eq!(ws.check_file(&rel(&ws, "missing")), Ok(false));
        assert_eq!(ws.check_file(&rel(&ws, "src/a.txt")), Ok(true));
    }

    #[test]
    fn limit_applies_to_bytes_actually_read() {
        let f = fixture();
        let ws = WorkspaceFs::open(&f.root).unwrap();
        fs::write(f.root.join("big.txt"), "x".repeat(11)).unwrap();
        assert_eq!(
            ws.read(&rel(&ws, "big.txt"), 10, &never),
            Err(AccessError::TooLarge { limit: 10 })
        );
        // Grows past the limit after it was opened and its size checked.
        fs::write(f.root.join("grow.txt"), "12345").unwrap();
        let path = f.root.join("grow.txt");
        let mut hook = |stage| {
            if stage == Stage::AfterOpen {
                use std::io::Write;
                let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
                file.write_all(&[b'x'; 20]).unwrap();
            }
        };
        assert_eq!(
            ws.read_with(&rel(&ws, "grow.txt"), 10, &never, &mut hook),
            Err(AccessError::TooLarge { limit: 10 })
        );
        // Grows within the limit: a torn read.
        fs::write(&path, "12345").unwrap();
        let mut hook = |stage| {
            if stage == Stage::AfterOpen {
                use std::io::Write;
                let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
                file.write_all(b"67").unwrap();
            }
        };
        assert_eq!(
            ws.read_with(&rel(&ws, "grow.txt"), LIMIT, &never, &mut hook),
            Err(AccessError::Changed)
        );
    }

    #[test]
    fn cancellation_stops_reads() {
        let f = fixture();
        let ws = WorkspaceFs::open(&f.root).unwrap();
        assert_eq!(
            ws.read(&rel(&ws, "src/a.txt"), LIMIT, &|| true),
            Err(AccessError::Cancelled)
        );
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::symlink;

        #[test]
        fn another_spelling_of_the_root_resolves_but_links_below_do_not() {
            let f = fixture();
            let ws = WorkspaceFs::open(&f.root).unwrap();
            // An alias of the root itself, outside it (like macOS /var).
            let alias = f.outside.join("alias");
            symlink(&f.root, &alias).unwrap();
            let rel = ws.relative(&alias.join("src/a.txt")).unwrap();
            assert_eq!(ws.join(&rel), f.root.join("src/a.txt"));
            assert!(ws.read(&rel, LIMIT, &never).is_ok());
            // A link below the root is still not followed.
            symlink(&f.outside, f.root.join("out")).unwrap();
            let rel = ws.relative(&f.root.join("out/a.txt")).unwrap();
            assert_eq!(ws.read(&rel, LIMIT, &never), Err(AccessError::Link));
            // A path that only reaches the root through a link inside it
            // is not an alias of the root.
            let rel = ws.relative(&alias.join("out/a.txt")).unwrap();
            assert_eq!(ws.read(&rel, LIMIT, &never), Err(AccessError::Link));
            // Elsewhere stays outside.
            assert_eq!(
                ws.relative(&f.outside.join("a.txt")).unwrap_err(),
                AccessError::Outside
            );
        }

        /// rustix has no `mknodat` on Apple platforms; use the `mkfifo`
        /// tool there.
        fn make_fifo(path: &Path) {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            rustix::fs::mknodat(
                rustix::fs::CWD,
                path,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::from_raw_mode(0o600),
                0,
            )
            .unwrap();
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(path)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        #[test]
        fn final_and_parent_links_are_refused() {
            let f = fixture();
            let ws = WorkspaceFs::open(&f.root).unwrap();
            symlink(f.outside.join("a.txt"), f.root.join("file-link")).unwrap();
            symlink(&f.outside, f.root.join("dir-link")).unwrap();
            // Inside-pointing links are not followed either.
            symlink(f.root.join("src"), f.root.join("inner-link")).unwrap();
            for path in [
                "file-link",
                "dir-link/a.txt",
                "dir-link/deep/b.txt",
                "inner-link/a.txt",
            ] {
                assert_eq!(
                    ws.read(&rel(&ws, path), LIMIT, &never),
                    Err(AccessError::Link),
                    "{path}"
                );
            }
        }

        #[test]
        fn special_files_are_refused_without_blocking() {
            let f = fixture();
            let ws = WorkspaceFs::open(&f.root).unwrap();
            make_fifo(&f.root.join("pipe"));
            assert_eq!(
                ws.read(&rel(&ws, "pipe"), LIMIT, &never),
                Err(AccessError::NotRegular("named pipe"))
            );
        }

        /// Swap `inside` for a link to `outside` (keeping the original
        /// aside), as an attacker racing the reader would.
        fn swap_for_link(inside: &Path, outside: &Path) {
            let aside = inside.with_extension("aside");
            fs::rename(inside, aside).unwrap();
            symlink(outside, inside).unwrap();
        }

        #[test]
        fn parent_swapped_at_every_component_never_reads_outside() {
            // Parent folder `src` and nested `src/deep`, each swapped just
            // before it is opened, just before the final open and just
            // after it.
            let stages = [
                Stage::Component(0),
                Stage::Component(1),
                Stage::Component(2),
                Stage::BeforeOpen,
                Stage::AfterOpen,
            ];
            for swapped in ["src", "src/deep"] {
                for at in stages {
                    let f = fixture();
                    let ws = WorkspaceFs::open(&f.root).unwrap();
                    let target = f.root.join(swapped);
                    let to = if swapped == "src" {
                        f.outside.clone()
                    } else {
                        f.outside.join("deep")
                    };
                    // `src` -> outside also needs `outside/deep/b.txt`.
                    let mut done = false;
                    let mut hook = |stage| {
                        if stage == at && !done {
                            done = true;
                            swap_for_link(&target, &to);
                        }
                    };
                    let result =
                        ws.read_with(&rel(&ws, "src/deep/b.txt"), LIMIT, &never, &mut hook);
                    match result {
                        Ok(bytes) => assert_eq!(bytes, b"inside b", "{swapped} at {at:?}"),
                        Err(err) => assert!(
                            matches!(err, AccessError::Link | AccessError::NotFound),
                            "{swapped} at {at:?}: {err:?}"
                        ),
                    }
                }
            }
        }

        #[test]
        fn final_file_swapped_after_check_is_refused() {
            let f = fixture();
            let ws = WorkspaceFs::open(&f.root).unwrap();
            let target = f.root.join("src/a.txt");
            let outside = f.outside.join("a.txt");
            let mut hook = |stage| {
                if stage == Stage::BeforeOpen {
                    swap_for_link(&target, &outside);
                }
            };
            assert_eq!(
                ws.read_with(&rel(&ws, "src/a.txt"), LIMIT, &never, &mut hook),
                Err(AccessError::Link)
            );
            // Swapped for a FIFO after the check: opened non-blocking and
            // refused by the handle's type.
            let f = fixture();
            let ws = WorkspaceFs::open(&f.root).unwrap();
            let target = f.root.join("src/a.txt");
            let mut hook = |stage| {
                if stage == Stage::BeforeOpen {
                    fs::remove_file(&target).unwrap();
                    make_fifo(&target);
                }
            };
            assert_eq!(
                ws.read_with(&rel(&ws, "src/a.txt"), LIMIT, &never, &mut hook),
                Err(AccessError::NotRegular("named pipe"))
            );
        }

        #[test]
        fn walk_never_enters_links_even_when_swapped_after_listing() {
            let f = fixture();
            let ws = WorkspaceFs::open(&f.root).unwrap();
            symlink(&f.outside, f.root.join("linked")).unwrap();
            let budget = WalkBudget {
                max_entries: 1000,
                max_depth: 10,
                max_dir_entries: 1000,
            };
            let deep = f.root.join("src/deep");
            let to = f.outside.join("deep");
            let mut swapped = false;
            let mut hook = |stage| {
                // After the root is listed, `src/deep` becomes a link.
                if stage == Stage::Listed && !swapped {
                    swapped = true;
                    swap_for_link(&deep, &to);
                }
            };
            let mut seen = Vec::new();
            let mut contents = Vec::new();
            ws.walk_with(
                &RelPath::default(),
                &budget,
                &never,
                &mut |rel, kind| {
                    seen.push((rel.display(), kind));
                    if kind == EntryKind::File
                        && let Ok(bytes) = ws.read(rel, LIMIT, &never)
                    {
                        contents.push(String::from_utf8(bytes).unwrap());
                    }
                    Visit::Continue
                },
                &mut hook,
            )
            .unwrap();
            assert!(
                !seen.iter().any(|(p, _)| p.starts_with("linked")),
                "{seen:?}"
            );
            assert!(!contents.iter().any(|c| c == CANARY), "{contents:?}");
        }
    }

    #[test]
    fn walk_is_bounded_by_entries_depth_and_cancellation() {
        let f = fixture();
        // A huge folder with few files: empty folders still count.
        for i in 0..200 {
            fs::create_dir(f.root.join(format!("empty{i:03}"))).unwrap();
        }
        // A deep tree of empty folders.
        let mut deep = f.root.join("zdeep");
        for _ in 0..40 {
            deep.push("d");
        }
        fs::create_dir_all(&deep).unwrap();
        let ws = WorkspaceFs::open(&f.root).unwrap();
        let mut count = 0;
        let budget = WalkBudget {
            max_entries: 50,
            max_depth: 64,
            max_dir_entries: 10_000,
        };
        let stop = ws
            .walk(&RelPath::default(), &budget, &never, &mut |_, _| {
                count += 1;
                Visit::Continue
            })
            .unwrap();
        assert_eq!(stop, Some(WalkStop::Entries));
        assert!(count <= 50, "{count}");

        let budget = WalkBudget {
            max_entries: 100_000,
            max_depth: 8,
            max_dir_entries: 10_000,
        };
        let mut deepest = 0;
        let stop = ws
            .walk(&rel(&ws, "zdeep"), &budget, &never, &mut |rel, _| {
                deepest = deepest.max(rel.0.len());
                Visit::Continue
            })
            .unwrap();
        assert_eq!(stop, Some(WalkStop::Depth));
        assert!(deepest <= 9, "{deepest}");

        let budget = WalkBudget {
            max_entries: 100_000,
            max_depth: 64,
            max_dir_entries: 20,
        };
        let stop = ws
            .walk(&RelPath::default(), &budget, &never, &mut |_, _| {
                Visit::Continue
            })
            .unwrap();
        assert_eq!(stop, Some(WalkStop::DirEntries));

        let calls = std::cell::Cell::new(0);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() > 5
        };
        let stop = ws
            .walk(&RelPath::default(), &budget, &cancel, &mut |_, _| {
                Visit::Continue
            })
            .unwrap();
        assert_eq!(stop, Some(WalkStop::Cancelled));
        assert!(calls.get() < 20, "cancellation is checked per entry");
    }
}
