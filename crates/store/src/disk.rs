use std::fmt;
use std::io::{self, ErrorKind};

/// What a file is opened for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "every disk has to do all of it")]
pub enum Access {
    /// To read it, whoever writes it.
    Read,
    /// To write it, alone.
    Write,
    /// The same, a new one.
    Create,
}

/// Where the sessions are: files in folders, one level deep. [`Os`](crate::Os)
/// is the real one. Its calls block (never for long, but for
/// [`File::sync`]).
pub trait Disk: Send + Sync + fmt::Debug {
    /// The names of all folders (none if there is no place for them yet).
    ///
    /// # Errors
    /// They cannot be read.
    fn folders(&self) -> io::Result<Vec<String>>;

    /// The names of the files in `folder` (none if there is no such folder),
    /// and when each last changed, in nanoseconds since the Unix epoch.
    ///
    /// # Errors
    /// They cannot be read.
    fn files(&self, folder: &str) -> io::Result<Vec<(String, u64)>>;

    /// Where that is, for people.
    fn path(&self, folder: &str, name: &str) -> String;

    /// Open a file. For [`Access::Create`] its folder is made if need be.
    ///
    /// # Errors
    /// [`ErrorKind::ResourceBusy`]: somebody else writes it;
    /// [`ErrorKind::NotFound`]; or anything else.
    fn open(&self, folder: &str, name: &str, access: Access) -> io::Result<Box<dyn File>>;
}

/// An open file. One opened to be written is so by nobody else until it is
/// dropped, or its process is gone.
pub trait File: Send + Sync + fmt::Debug {
    /// How long it is.
    ///
    /// # Errors
    /// The disk's.
    fn size(&self) -> io::Result<u64>;

    /// Read some of what is `at` this byte; how much (0: nothing is there).
    ///
    /// # Errors
    /// The disk's.
    fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<usize>;

    /// Add `bytes` at the end, which is `at` this byte. If it fails, a part
    /// of them may be there.
    ///
    /// # Errors
    /// The disk's.
    fn append(&self, bytes: &[u8], at: u64) -> io::Result<()>;

    /// Cut it off.
    ///
    /// # Errors
    /// The disk's.
    fn truncate(&self, size: u64) -> io::Result<()>;

    /// Have what was written survive a power cut. May take milliseconds, or
    /// a lot more on a slow disk.
    ///
    /// # Errors
    /// The disk's: some of it may be lost.
    fn sync(&self) -> io::Result<()>;
}

/// Fill `buf` from `at`.
pub(crate) fn read_exact(file: &dyn File, mut buf: &mut [u8], mut at: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match file.read_at(buf, at) {
            // Somebody cut it off since we asked for its size.
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
