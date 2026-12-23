use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::disk::{Access, Disk, File};

/// The real disk: folders in `<state dir>/sessions`, for this user alone.
#[derive(Clone, Debug)]
pub struct Os(PathBuf);

impl Os {
    /// In `state_dir`, the place the OS has for such data of this user
    /// (`os::Env::state_dir`). Nothing is made yet.
    pub fn new(state_dir: &Path) -> Self {
        Self(state_dir.join("sessions"))
    }
}

/// What `dir` holds; nothing if it is not there.
fn list(dir: &Path) -> io::Result<impl Iterator<Item = (String, fs::DirEntry)> + use<>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        entries => entries.ok(),
    };
    let entries = entries.into_iter().flatten().filter_map(Result::ok);
    Ok(entries.filter_map(|e| Some((e.file_name().into_string().ok()?, e))))
}

fn busy() -> io::Error {
    io::Error::new(ErrorKind::ResourceBusy, "the session is open elsewhere")
}

impl Disk for Os {
    fn folders(&self) -> io::Result<Vec<String>> {
        let dirs = list(&self.0)?.filter(|(_, e)| e.file_type().is_ok_and(|t| t.is_dir()));
        Ok(dirs.map(|(name, _)| name).collect())
    }

    fn files(&self, folder: &str) -> io::Result<Vec<(String, u64)>> {
        // (One call a file on Unix, none on Windows.)
        let files = list(&self.0.join(folder))?.filter_map(|(name, e)| {
            let meta = e.metadata().ok().filter(fs::Metadata::is_file)?;
            let changed = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
            Some((name, u64::try_from(changed.as_nanos()).ok()?))
        });
        Ok(files.collect())
    }

    fn path(&self, folder: &str, name: &str) -> String {
        self.0
            .join(folder)
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    fn open(&self, folder: &str, name: &str, access: Access) -> io::Result<Box<dyn File>> {
        let folder = self.0.join(folder);
        let mut options = OpenOptions::new();
        options.read(true).create_new(access == Access::Create);
        sys::prepare(&mut options, access);
        if access == Access::Create {
            let mut dirs = fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut dirs, 0o700);
            dirs.recursive(true).create(&folder)?;
        }
        sys::check(&self.0)?;
        let file = options.open(folder.join(name)).map_err(sys::explain)?;
        if !file.metadata()?.is_file() {
            return Err(ErrorKind::InvalidInput.into());
        }
        sys::lock(&file, access)?;
        let new = (access == Access::Create).then_some(folder);
        Ok(Box::new(Open {
            file,
            new: std::sync::Mutex::new(new),
        }))
    }
}

#[derive(Debug)]
struct Open {
    file: fs::File,
    /// The folder of a new file, which must be synced too, once.
    new: std::sync::Mutex<Option<PathBuf>>,
}

impl File for Open {
    fn size(&self) -> io::Result<u64> {
        self.file.metadata().map(|m| m.len())
    }

    fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<usize> {
        sys::read_at(&self.file, buf, at)
    }

    fn append(&self, bytes: &[u8], at: u64) -> io::Result<()> {
        sys::append(&self.file, bytes, at)
    }

    fn truncate(&self, size: u64) -> io::Result<()> {
        self.file.set_len(size)
    }

    fn sync(&self) -> io::Result<()> {
        sys::sync(&self.file)?;
        let mut new = self
            .new
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(folder) = &*new {
            sys::sync_names(folder)?;
            *new = None;
        }
        Ok(())
    }
}

#[cfg(unix)]
mod sys {
    use std::fs::{self, File, OpenOptions, TryLockError};
    use std::io::{self, ErrorKind, Write as _};
    use std::os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _};
    use std::path::Path;

    use rustix::fs::OFlags;

    use super::{Access, busy};

    pub(super) fn prepare(options: &mut OpenOptions, access: Access) {
        // No link is followed, and no pipe waited for, in place of the file.
        let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
        options
            .append(access != Access::Read)
            .mode(0o600)
            .custom_flags(flags.bits().cast_signed());
    }

    /// Nobody but this user can put anything in `dir`: so all below it is
    /// what we made it.
    pub(super) fn check(dir: &Path) -> io::Result<()> {
        let meta = fs::metadata(dir)?;
        let ours = meta.uid() == rustix::process::geteuid().as_raw();
        if ours && meta.mode() & 0o022 == 0 {
            return Ok(());
        }
        let why = format!("{} is open to others", dir.display());
        Err(io::Error::new(ErrorKind::PermissionDenied, why))
    }

    pub(super) fn explain(e: io::Error) -> io::Error {
        e
    }

    /// `flock`: for those who ask, and until the file is closed.
    pub(super) fn lock(file: &File, access: Access) -> io::Result<()> {
        if access == Access::Read {
            return Ok(());
        }
        file.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => busy(),
            TryLockError::Error(e) => e,
        })
    }

    pub(super) fn read_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
        file.read_at(buf, at)
    }

    /// (`O_APPEND`: at the end, wherever that is.)
    pub(super) fn append(mut file: &File, bytes: &[u8], _: u64) -> io::Result<()> {
        file.write_all(bytes)
    }

    #[cfg(not(target_vendor = "apple"))]
    pub(super) fn sync(file: &File) -> io::Result<()> {
        file.sync_data()
    }

    /// The drive gets all of it and keeps the order: a power cut costs the
    /// last moments at most, never the middle. (std would have the drive empty
    /// its cache, which Apple advises against for a file like this.)
    #[cfg(target_vendor = "apple")]
    pub(super) fn sync(file: &File) -> io::Result<()> {
        use std::os::fd::AsRawFd as _;
        // SAFETY: the file is open; the call takes no memory of ours.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } != -1 {
            return Ok(());
        }
        // Not every file system has that.
        Ok(rustix::fs::fsync(file)?)
    }

    /// Have the names of a new file and its folder survive as well.
    pub(super) fn sync_names(folder: &Path) -> io::Result<()> {
        for dir in [Some(folder), folder.parent()].into_iter().flatten() {
            rustix::fs::fsync(File::open(dir)?)?;
        }
        Ok(())
    }
}

#[cfg(windows)]
mod sys {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::{FileExt as _, OpenOptionsExt as _};
    use std::path::Path;

    use super::{Access, busy};

    const FILE_SHARE_READ: u32 = 1;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    /// Whoever writes shares the file with readers only, and another writer
    /// does not get to open it. (A lock would keep readers out too.)
    pub(super) fn prepare(options: &mut OpenOptions, access: Access) {
        if access != Access::Read {
            // Not `append`, which could not cut anything off.
            options.write(true).share_mode(FILE_SHARE_READ);
        }
    }

    pub(super) fn explain(e: io::Error) -> io::Error {
        if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
            busy()
        } else {
            e
        }
    }

    /// The user's own folder has the right access list, and all in it
    /// inherits that.
    #[expect(clippy::unnecessary_wraps, reason = "it can fail elsewhere")]
    pub(super) fn check(_: &Path) -> io::Result<()> {
        Ok(())
    }

    #[expect(clippy::unnecessary_wraps, reason = "it can fail elsewhere")]
    pub(super) fn lock(_: &File, _: Access) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn read_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
        file.seek_read(buf, at)
    }

    pub(super) fn append(file: &File, mut bytes: &[u8], mut at: u64) -> io::Result<()> {
        while !bytes.is_empty() {
            let n = file.seek_write(bytes, at)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
            at += n as u64;
        }
        Ok(())
    }

    /// `FlushFileBuffers`.
    pub(super) fn sync(file: &File) -> io::Result<()> {
        file.sync_data()
    }

    /// NTFS has its names in a journal of its own.
    #[expect(clippy::unnecessary_wraps, reason = "it can fail elsewhere")]
    pub(super) fn sync_names(_: &Path) -> io::Result<()> {
        Ok(())
    }
}
