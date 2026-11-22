//! find: git index snapshot and fuzzy path scorer; pure, sync, no OS dependency beyond `std::fs`.

#![expect(
    unused_variables,
    reason = "Phase 0: §C stubs; the work units fill the bodies"
)]

mod files;
mod repo;

pub(crate) use files::{Entry, Files, Hit, Scratch};
pub(crate) use repo::{Repo, Stamp};

/// A `find` failure. `Copy` and allocation-free: the kind is data, not text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Error {
    /// The OS reported an I/O error of this kind.
    Io(std::io::ErrorKind),
    /// The index or a `.git` file is malformed; the string names the check that failed.
    Corrupt(&'static str),
    /// The repository uses a format this crate does not read; the string names it.
    Unsupported(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(kind) => write!(f, "I/O error: {kind}"),
            Self::Corrupt(what) => write!(f, "corrupt git data: {what}"),
            Self::Unsupported(what) => write!(f, "unsupported git data: {what}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.kind())
    }
}

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn io_errors_keep_their_kind() {
        let error = Error::from(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(error, Error::Io(std::io::ErrorKind::NotFound));
    }

    #[test]
    fn display_names_the_failure() {
        assert_eq!(
            Error::Corrupt("index checksum").to_string(),
            "corrupt git data: index checksum"
        );
    }
}
