//! Create, rename and delete files and folders in the open folder.
//!
//! Every operation is checked on the calling thread (inside the folder,
//! plain names, never the folder itself, no links followed) and then runs
//! on the background pool. Results arrive through [`Ide::poll`]: open
//! documents follow a rename, deleted ones are closed, and the explorer is
//! refreshed.
//!
//! Renames and creations never replace an existing entry. On Linux this is
//! enforced by the kernel (`RENAME_NOREPLACE`, `O_EXCL`); elsewhere a rename
//! checks first, which leaves a short window documented in the lifecycle
//! page. Deletion is permanent; the UI asks first.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use super::{Ide, IdeEvent, Notice, PendingJob};
use crate::background::{Busy, Job};

/// A file operation, checked and ready to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOp {
    CreateFile(PathBuf),
    CreateFolder(PathBuf),
    Rename { from: PathBuf, to: PathBuf },
    Delete(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FileOpError {
    #[error("no folder is open")]
    NoWorkspace,
    #[error("{0} is outside the open folder")]
    Outside(String),
    #[error("`{0}` is not a valid name")]
    InvalidName(String),
    #[error("the open folder itself cannot be renamed or deleted here")]
    Root,
    #[error("{0} has unsaved changes; save or discard them first")]
    Unsaved(String),
    #[error("{0} already exists")]
    Exists(String),
    #[error("{0} is still being saved; try again when that save finishes")]
    Saving(String),
    #[error("{0}")]
    Io(String),
    #[error(transparent)]
    Busy(#[from] Busy),
}

impl FileOp {
    pub(crate) fn run(&self) -> Result<(), String> {
        let describe = |err: io::Error| crate::fsio::describe(&err);
        match self {
            FileOp::CreateFile(path) => fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(|_| ())
                .map_err(describe),
            FileOp::CreateFolder(path) => fs::create_dir(path).map_err(describe),
            FileOp::Rename { from, to } => rename_no_replace(from, to).map_err(describe),
            FileOp::Delete(path) => {
                let meta = fs::symlink_metadata(path).map_err(describe)?;
                // A link is removed itself; its target is never touched.
                if meta.is_dir() {
                    fs::remove_dir_all(path).map_err(describe)
                } else {
                    fs::remove_file(path).map_err(describe)
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        // Filesystems without support: fall back to check-then-rename.
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS) => checked_rename(from, to),
        Err(err) => Err(err.into()),
    }
}

#[cfg(not(target_os = "linux"))]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    checked_rename(from, to)
}

fn checked_rename(from: &Path, to: &Path) -> io::Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the target already exists",
        ));
    }
    fs::rename(from, to)
}

fn plain_name(name: &str) -> Result<&str, FileOpError> {
    let invalid = || FileOpError::InvalidName(name.to_owned());
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None)
            if !name.contains(['/', '\\']) && name.trim() == name && !name.is_empty() =>
        {
            Ok(name)
        }
        _ => Err(invalid()),
    }
}

impl Ide {
    /// An existing entry inside the open folder, not followed if a link,
    /// and not the folder itself.
    fn existing_in_workspace(&self, path: &Path) -> Result<PathBuf, FileOpError> {
        let root = self
            .workspace
            .as_ref()
            .ok_or(FileOpError::NoWorkspace)?
            .root()
            .to_path_buf();
        let outside = || FileOpError::Outside(path.display().to_string());
        let name = match path.components().next_back() {
            Some(Component::Normal(name)) => name.to_owned(),
            _ => return Err(outside()),
        };
        let parent = path.parent().ok_or_else(outside)?;
        let parent = crate::workspace::canonicalize(parent).map_err(|_| outside())?;
        let resolved = parent.join(name);
        if resolved == root {
            return Err(FileOpError::Root);
        }
        if !resolved.starts_with(&root) {
            return Err(outside());
        }
        fs::symlink_metadata(&resolved)
            .map_err(|err| FileOpError::Io(crate::fsio::describe(&err)))?;
        Ok(resolved)
    }

    /// A folder inside (or equal to) the open folder.
    fn folder_in_workspace(&self, dir: &Path) -> Result<PathBuf, FileOpError> {
        let root = self
            .workspace
            .as_ref()
            .ok_or(FileOpError::NoWorkspace)?
            .root()
            .to_path_buf();
        let resolved = crate::workspace::canonicalize(dir)
            .map_err(|_| FileOpError::Outside(dir.display().to_string()))?;
        if !resolved.starts_with(&root) || !resolved.is_dir() {
            return Err(FileOpError::Outside(dir.display().to_string()));
        }
        Ok(resolved)
    }

    fn new_entry(&self, dir: &Path, name: &str) -> Result<PathBuf, FileOpError> {
        let dir = self.folder_in_workspace(dir)?;
        let target = dir.join(plain_name(name)?);
        if fs::symlink_metadata(&target).is_ok() {
            return Err(FileOpError::Exists(name.to_owned()));
        }
        Ok(target)
    }

    /// Create an empty file in `dir`; it opens when created.
    pub fn create_file(&mut self, dir: &Path, name: &str) -> Result<PathBuf, FileOpError> {
        let target = self.new_entry(dir, name)?;
        self.submit_file_op(FileOp::CreateFile(target.clone()))?;
        Ok(target)
    }

    pub fn create_folder(&mut self, dir: &Path, name: &str) -> Result<PathBuf, FileOpError> {
        let target = self.new_entry(dir, name)?;
        self.submit_file_op(FileOp::CreateFolder(target.clone()))?;
        Ok(target)
    }

    /// Rename a file or folder in place. Open documents (including unsaved
    /// ones) follow it.
    pub fn rename_path(&mut self, path: &Path, new_name: &str) -> Result<PathBuf, FileOpError> {
        let from = self.existing_in_workspace(path)?;
        self.refuse_while_saving(&from)?;
        let parent = from.parent().expect("inside the workspace").to_path_buf();
        let target = parent.join(plain_name(new_name)?);
        if fs::symlink_metadata(&target).is_ok() {
            return Err(FileOpError::Exists(new_name.to_owned()));
        }
        self.submit_file_op(FileOp::Rename {
            from,
            to: target.clone(),
        })?;
        Ok(target)
    }

    /// Delete a file or folder permanently. Refuses while a document inside
    /// has unsaved changes unless `discard_unsaved`.
    pub fn delete_path(&mut self, path: &Path, discard_unsaved: bool) -> Result<(), FileOpError> {
        let target = self.existing_in_workspace(path)?;
        self.refuse_while_saving(&target)?;
        if !discard_unsaved
            && let Some(doc) = self
                .documents
                .values()
                .find(|d| d.path.starts_with(&target) && d.is_dirty())
        {
            return Err(FileOpError::Unsaved(doc.file_name()));
        }
        self.submit_file_op(FileOp::Delete(target))
    }

    /// A save in flight would write the old path after the move or
    /// deletion, recreating the file there.
    fn refuse_while_saving(&self, target: &Path) -> Result<(), FileOpError> {
        match self
            .documents
            .values()
            .find(|d| d.path.starts_with(target) && self.is_saving(d.id))
        {
            Some(doc) => Err(FileOpError::Saving(doc.file_name())),
            None => Ok(()),
        }
    }

    fn submit_file_op(&mut self, op: FileOp) -> Result<(), FileOpError> {
        let id = self.background.submit(Job::FileOp(op.clone()))?;
        self.jobs.insert(
            id,
            PendingJob::FileOp {
                epoch: self.workspace_epoch,
                op,
            },
        );
        Ok(())
    }

    pub(super) fn finish_file_op(
        &mut self,
        epoch: u64,
        op: FileOp,
        result: Result<(), String>,
        events: &mut Vec<IdeEvent>,
    ) {
        if epoch != self.workspace_epoch {
            return;
        }
        if let Err(message) = result {
            let what = match &op {
                FileOp::CreateFile(p) | FileOp::CreateFolder(p) => format!("create {}", name(p)),
                FileOp::Rename { from, .. } => format!("rename {}", name(from)),
                FileOp::Delete(p) => format!("delete {}", name(p)),
            };
            events.push(IdeEvent::Notice(Notice::Error(format!(
                "Could not {what}: {message}"
            ))));
            return;
        }
        match &op {
            FileOp::CreateFile(path) => {
                if let Err(err) = self.start_open(path, None) {
                    events.push(IdeEvent::Notice(Notice::Warning(format!(
                        "Created {}, but could not open it: {err}",
                        name(path)
                    ))));
                }
            }
            FileOp::CreateFolder(_) => {}
            FileOp::Rename { from, to } => {
                let moved: Vec<_> = self
                    .documents
                    .values()
                    .filter(|d| d.path.starts_with(from))
                    .map(|d| d.id)
                    .collect();
                for id in moved {
                    let old = self.documents[&id].path.clone();
                    let relative = old.strip_prefix(from).expect("filtered above");
                    // `join("")` would add a trailing separator.
                    let new = if relative.as_os_str().is_empty() {
                        to.clone()
                    } else {
                        to.join(relative)
                    };
                    self.relocate_document(id, new);
                }
            }
            FileOp::Delete(path) => {
                let gone: Vec<_> = self
                    .documents
                    .values()
                    .filter(|d| d.path.starts_with(path))
                    .map(|d| d.id)
                    .collect();
                for id in gone {
                    let _ = self.close_document(id, true);
                }
            }
        }
        self.invalidate_file_list();
        if let Err(err) = self.refresh_tree() {
            log::warn!("explorer refresh after a file operation: {err}");
        }
        events.push(IdeEvent::Changed);
    }
}

fn name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_must_be_single_plain_components() {
        for bad in ["", "..", ".", "a/b", "a\\b", " lead", "trail ", "/abs"] {
            assert!(plain_name(bad).is_err(), "{bad:?}");
        }
        for good in ["a.rs", ".gitignore", "naïve name.txt"] {
            assert!(plain_name(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn rename_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        assert!(rename_no_replace(&a, &b).is_err());
        assert_eq!(fs::read_to_string(&b).unwrap(), "b");
        let c = dir.path().join("c");
        rename_no_replace(&a, &c).unwrap();
        assert_eq!(fs::read_to_string(&c).unwrap(), "a");
    }
}
