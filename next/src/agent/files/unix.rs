//! The Unix directory walk: one name at a time with `openat` and `O_NOFOLLOW`, so a link that
//! appears in the working directory's tree is refused whenever it is met, and everything done
//! to a directory goes through its open descriptor, never through its path again.

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::unix::ffi::OsStringExt,
    path::Path,
};

use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, CWD, FileType, Mode, OFlags},
    io::Errno,
};

use super::{Missing, denied};

/// An open directory; its entries are reached by name relative to it.
#[derive(Debug)]
pub(super) struct Dir(OwnedFd);

/// An `openat` failure, with the refusal of a link told apart from the rest.
fn refused(errno: Errno) -> io::Error {
    match errno {
        // `O_NOFOLLOW` on a link is `ELOOP` (and `ENOTDIR` with `O_DIRECTORY`).
        Errno::LOOP | Errno::NOTDIR => denied("not a plain file or directory (links are refused)"),
        errno => errno.into(),
    }
}

impl Dir {
    /// The working directory itself, which is trusted to be what its path names.
    pub(super) fn root(path: &Path) -> io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        Ok(Self(fs::openat(CWD, path, flags, Mode::empty())?))
    }

    /// The directory `name` here, created first when `create` is set; a link is refused.
    pub(super) fn child(&self, name: &OsStr, missing: Missing) -> io::Result<Self> {
        if missing == Missing::Create {
            match fs::mkdirat(&self.0, name, Mode::from_raw_mode(0o777)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(errno) => return Err(errno.into()),
            }
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        fs::openat(&self.0, name, flags, Mode::empty())
            .map(|fd| Self(fd))
            .map_err(refused)
    }

    /// The file `name` here for reading; a link is refused. Opened without blocking, so a
    /// pipe cannot hang the open (the caller checks it is a regular file).
    pub(super) fn open(&self, name: &OsStr) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        fs::openat(&self.0, name, flags, Mode::empty())
            .map(File::from)
            .map_err(refused)
    }

    /// A new file `name` here for writing; an existing name (a link included) is an error.
    pub(super) fn create(&self, name: &OsStr) -> io::Result<File> {
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        fs::openat(&self.0, name, flags, Mode::from_raw_mode(0o666))
            .map(File::from)
            .map_err(Into::into)
    }

    /// Renames `from` to `to` within this directory, replacing `to`.
    pub(super) fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        Ok(fs::renameat(&self.0, from, &self.0, to)?)
    }

    /// Removes the file `name`.
    pub(super) fn remove(&self, name: &OsStr) -> io::Result<()> {
        Ok(fs::unlinkat(&self.0, name, AtFlags::empty())?)
    }

    /// The entries as `(name, is a directory)`; a link is not a directory.
    pub(super) fn entries(&self) -> io::Result<impl Iterator<Item = io::Result<(OsString, bool)>>> {
        let dir = fs::Dir::read_from(&self.0)?;
        Ok(dir.filter_map(move |entry| {
            let entry = match entry {
                Ok(entry) => entry,
                Err(errno) => return Some(Err(errno.into())),
            };
            let name = entry.file_name();
            if name == c"." || name == c".." {
                return None;
            }
            let is_dir = match entry.file_type() {
                FileType::Unknown => fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)
                    .map(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Directory),
                kind => Ok(kind == FileType::Directory),
            };
            Some(
                is_dir
                    .map(|is_dir| (OsString::from_vec(name.to_bytes().to_vec()), is_dir))
                    .map_err(Into::into),
            )
        }))
    }
}
