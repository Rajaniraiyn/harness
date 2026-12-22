//! Workspace file candidates from `.git/index` and fuzzy ranking (pure).
//!
//! Files come straight from git's own index (versions 2–4, SHA-1 or
//! SHA-256): no process, no directory walk, no watcher. Folders are derived
//! from the file paths, so `src/` is a candidate next to `src/main.rs`.
//!
//! The crate never touches the OS. Discovery is a step-wise state machine
//! ([`Discover`]) the caller answers with stat/read results (or [`discover`]
//! over a synchronous [`Probe`]); the index arrives as bytes
//! ([`Files::parse`]).
//!
//! Intended app protocol: discover once through `os::Fs`; read
//! [`Repo::index`] (check its size against [`MAX_INDEX_BYTES`] first) off the
//! UI path and [`Files::parse`] it; keep the `os::Meta` (len, mtime) it was
//! read with. When a new mention starts, stat the index once; if the stamp
//! changed, reload and [`Files::update`] (a failed parse keeps the old
//! listing). After a mention is accepted, [`Files::boost`] it.
//!
//! ```
//! let mut files = find::Files::from_paths(["src/main.rs", "README.md"]);
//! let hits = files.search("main", 10);
//! assert_eq!(hits[0].path, "src/main.rs");
//! assert_eq!(hits[0].positions, [4, 5, 6, 7]);
//! ```
#![forbid(unsafe_code)]

mod discover;
mod files;
mod index;
mod score;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(any(test, kani))]
mod verify;

pub use discover::{Answer, Discover, Hash, Kind, Probe, Repo, Step, discover};
pub use files::{BONUS_BOOST, Files, Id, Match};
pub use index::{IndexError, MAX_INDEX_BYTES, MAX_PATH};
