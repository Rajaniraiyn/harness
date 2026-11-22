//! The git repository behind a [`Files`] listing: discovery, index stamp and load.

use crate::cli::find::{Error, Files};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A git work tree and its git directory, as found by [`Repo::discover`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Repo {
    /// Placeholder: the work tree root. U12 keeps the real layout.
    work_tree: PathBuf,
    /// Placeholder: the resolved git dir (`gitdir:` indirection, linked worktrees).
    git_dir: PathBuf,
}

/// Identity of the index file at one moment: length, mtime and file id.
///
/// Equal stamps mean an unchanged index. The fields are placeholders until U12.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    len: u64,
    mtime: SystemTime,
    file_id: u128,
}

impl Repo {
    /// Finds the git repository whose work tree contains `dir`, walking up from `dir`.
    ///
    /// Follows a `.git` file's `gitdir:` line, so linked worktrees and submodules resolve to
    /// their own git dir. Returns `Ok(None)` when no ancestor of `dir` is a repository.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when a `.git` entry cannot be read; [`Error::Corrupt`] when a `.git` file
    /// has no valid `gitdir:` line.
    ///
    /// # Panics
    ///
    /// Panics until U12 implements it.
    pub(crate) fn discover(dir: &Path) -> Result<Option<Repo>, Error> {
        todo!("U12: walk up from dir, honoring .git dirs and gitdir: files")
    }

    /// The work tree root: the directory whose files the index lists.
    pub(crate) fn work_tree(&self) -> &Path {
        &self.work_tree
    }

    /// Stats the index file: the cheap check that a loaded [`Files`] is still current.
    ///
    /// Exactly one `stat`. A stamp that differs from [`Files::stamp`] means the index changed.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the index cannot be stat'ed, including when it does not exist.
    ///
    /// # Panics
    ///
    /// Panics until U12 implements it.
    pub(crate) fn stamp(&self) -> Result<Stamp, Error> {
        todo!("U12: stat the index file: len, mtime, file id")
    }

    /// Reads, validates and builds the listing. All or nothing: a bad index never yields a
    /// partial [`Files`].
    ///
    /// The stamp is taken before the read, so an index written during the load makes the
    /// listing look stale rather than current. The index is bounded to 256 MiB.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the index cannot be read; [`Error::Corrupt`] when it fails
    /// validation; [`Error::Unsupported`] for an index version outside 2–4.
    ///
    /// # Panics
    ///
    /// Panics until U12 implements it.
    pub(crate) fn load(&self) -> Result<Files, Error> {
        todo!("U12: read, validate and build the listing atomically")
    }
}
