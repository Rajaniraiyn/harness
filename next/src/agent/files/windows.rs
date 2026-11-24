//! The Windows directory walk: every directory on the way is opened without following
//! reparse points (symlinks and junctions are refused when met) and kept open, without
//! `FILE_SHARE_DELETE`, for as long as the walk lives, so none of them can be renamed or
//! replaced under it. What is opened below them by name therefore lands where the walk went.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::{Missing, denied};

/// An open directory and the open directories above it.
#[derive(Debug)]
pub(super) struct Dir {
    path: PathBuf,
    pin: Arc<Pin>,
}

#[derive(Debug)]
struct Pin {
    _handle: File,
    _parent: Option<Arc<Pin>>,
}

/// Fails when `file` (opened with `FILE_FLAG_OPEN_REPARSE_POINT`) is itself a reparse point.
fn plain(file: File) -> io::Result<File> {
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(denied("reparse points are refused"));
    }
    Ok(file)
}

/// A directory handle that blocks renaming and deleting the directory while it is open.
fn pinned() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    options
}

impl Dir {
    /// The working directory itself, which is trusted to be what its path names.
    pub(super) fn root(path: &Path) -> io::Result<Self> {
        let handle = pinned()
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            pin: Arc::new(Pin {
                _handle: handle,
                _parent: None,
            }),
        })
    }

    /// The directory `name` here, created first when `create` is set; a reparse point is
    /// refused.
    pub(super) fn child(&self, name: &OsStr, missing: Missing) -> io::Result<Self> {
        let path = self.path.join(name);
        if missing == Missing::Create {
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        let handle = plain(
            pinned()
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path)?,
        )?;
        if !handle.metadata()?.is_dir() {
            return Err(denied("parent must be a directory"));
        }
        Ok(Self {
            path,
            pin: Arc::new(Pin {
                _handle: handle,
                _parent: Some(Arc::clone(&self.pin)),
            }),
        })
    }

    /// The file `name` here for reading; a reparse point is refused.
    pub(super) fn open(&self, name: &OsStr) -> io::Result<File> {
        plain(
            OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.path.join(name))?,
        )
    }

    /// A new file `name` here for writing; an existing name is an error.
    pub(super) fn create(&self, name: &OsStr) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.path.join(name))
    }

    /// Renames `from` to `to` within this directory, replacing `to`.
    pub(super) fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        fs::rename(self.path.join(from), self.path.join(to))
    }

    /// Removes the file `name`.
    pub(super) fn remove(&self, name: &OsStr) -> io::Result<()> {
        fs::remove_file(self.path.join(name))
    }

    /// The entries as `(name, is a directory)`; a link is not a directory.
    pub(super) fn entries(&self) -> io::Result<impl Iterator<Item = io::Result<(OsString, bool)>>> {
        Ok(fs::read_dir(&self.path)?
            .map(|entry| entry.and_then(|e| Ok((e.file_name(), e.file_type()?.is_dir())))))
    }
}
