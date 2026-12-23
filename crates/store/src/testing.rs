//! A [`Disk`] in memory, which fails when told to.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, ErrorKind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::disk::{Access, Disk, File};

/// Something asked of a [`Memory`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "a test says what fails")]
pub enum Op {
    /// To open a file.
    Open,
    /// To read so many bytes.
    Read(usize),
    /// To add so many bytes.
    Append(usize),
    /// To cut a file off.
    Truncate,
    /// To make what was written last.
    Sync,
}

/// Says whether something fails, and after how many bytes (never all).
type Faults = Box<dyn FnMut(Op) -> Option<usize> + Send>;

#[derive(Default)]
struct State {
    files: BTreeMap<(String, String), Node>,
    /// Nanoseconds; every change is a second later.
    clock: u64,
    /// Counts the crashes: files opened before one are dead.
    life: u64,
    faults: Option<Faults>,
}

#[derive(Default)]
struct Node {
    bytes: Vec<u8>,
    /// So many of them survive a power cut.
    synced: usize,
    changed: u64,
    written: bool,
}

/// The disk. Clones are the same one.
#[derive(Clone, Default)]
pub struct Memory(Arc<Mutex<State>>);

impl fmt::Debug for Memory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Memory")
            .field("files", &self.lock().files.len())
            .finish_non_exhaustive()
    }
}

impl Memory {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// From here on ask `faults` whether something fails.
    pub fn set_faults(&self, faults: impl FnMut(Op) -> Option<usize> + Send + 'static) {
        self.lock().faults = Some(Box::new(faults));
    }

    /// The machine loses power. Of the bytes of each file that were not
    /// synced, as many stay as `keep` says of their number. Nothing is open
    /// any more, and nothing fails until [`set_faults`](Self::set_faults).
    pub fn crash(&self, mut keep: impl FnMut(usize) -> usize) {
        let mut state = self.lock();
        state.life += 1;
        state.faults = None;
        for node in state.files.values_mut() {
            let kept = node.synced + keep(node.bytes.len() - node.synced);
            node.bytes.truncate(kept);
            node.synced = node.bytes.len();
            node.written = false;
        }
    }

    /// Every file: folder, name, bytes.
    pub fn files(&self) -> Vec<(String, String, Vec<u8>)> {
        let state = self.lock();
        let files = state.files.iter();
        files
            .map(|((folder, name), node)| (folder.clone(), name.clone(), node.bytes.clone()))
            .collect()
    }

    /// Put a file there, whole and synced.
    pub fn put(&self, folder: &str, name: &str, bytes: Vec<u8>) {
        let mut state = self.lock();
        state.clock += 1_000_000_000;
        let node = Node {
            synced: bytes.len(),
            bytes,
            changed: state.clock,
            written: false,
        };
        state.files.insert((folder.into(), name.into()), node);
    }
}

fn fault() -> io::Error {
    io::Error::other("told to fail")
}

impl State {
    /// How much of `op` is done, and whether that is all.
    fn ask(&mut self, op: Op) -> Option<usize> {
        self.faults.as_mut().and_then(|faults| faults(op))
    }
}

impl Disk for Memory {
    fn folders(&self) -> io::Result<Vec<String>> {
        let state = self.lock();
        let mut folders: Vec<_> = state.files.keys().map(|(f, _)| f.clone()).collect();
        folders.dedup();
        Ok(folders)
    }

    fn files(&self, folder: &str) -> io::Result<Vec<(String, u64)>> {
        let state = self.lock();
        let files = state.files.iter().filter(|((f, _), _)| f == folder);
        Ok(files
            .map(|((_, n), node)| (n.clone(), node.changed))
            .collect())
    }

    fn path(&self, folder: &str, name: &str) -> String {
        format!("{folder}/{name}")
    }

    fn open(&self, folder: &str, name: &str, access: Access) -> io::Result<Box<dyn File>> {
        let mut state = self.lock();
        if state.ask(Op::Open).is_some() {
            return Err(fault());
        }
        let key = (folder.to_owned(), name.to_owned());
        let changed = state.clock;
        match (access, state.files.get_mut(&key)) {
            (Access::Create, Some(_)) => return Err(ErrorKind::AlreadyExists.into()),
            (Access::Create, None) => {
                let node = Node {
                    written: true,
                    changed,
                    ..Node::default()
                };
                state.files.insert(key.clone(), node);
            }
            (_, None) => return Err(ErrorKind::NotFound.into()),
            (Access::Write, Some(node)) if node.written => {
                return Err(ErrorKind::ResourceBusy.into());
            }
            (Access::Write, Some(node)) => node.written = true,
            (Access::Read, Some(_)) => {}
        }
        Ok(Box::new(Open {
            disk: self.clone(),
            key,
            life: state.life,
            writes: access != Access::Read,
        }))
    }
}

#[derive(Debug)]
struct Open {
    disk: Memory,
    key: (String, String),
    life: u64,
    writes: bool,
}

impl Open {
    /// Do something to the file; `None`: it was opened before a crash.
    fn with<T>(&self, act: impl FnOnce(&mut Node, u64) -> T) -> Option<T> {
        let mut state = self.disk.lock();
        let state = &mut *state;
        let node = state.files.get_mut(&self.key);
        node.filter(|_| state.life == self.life).map(|node| {
            state.clock += 1_000_000_000;
            act(node, state.clock)
        })
    }

    fn ask(&self, op: Op) -> Option<usize> {
        self.disk.lock().ask(op)
    }

    /// Do something that is done or fails as a whole.
    fn whole(&self, op: Op, act: impl FnOnce(&mut Node, u64)) -> io::Result<()> {
        if self.ask(op).is_some() {
            return Err(fault());
        }
        self.with(act).ok_or_else(fault)
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        if self.writes {
            self.with(|node, _| node.written = false);
        }
    }
}

impl File for Open {
    fn size(&self) -> io::Result<u64> {
        self.with(|node, _| node.bytes.len() as u64)
            .ok_or_else(fault)
    }

    fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<usize> {
        if self.ask(Op::Read(buf.len())).is_some() {
            return Err(fault());
        }
        self.with(|node, _| {
            let there = node.bytes.get(at as usize..).unwrap_or_default();
            let n = there.len().min(buf.len());
            buf[..n].copy_from_slice(&there[..n]);
            n
        })
        .ok_or_else(fault)
    }

    fn append(&self, bytes: &[u8], _: u64) -> io::Result<()> {
        let failed = self.ask(Op::Append(bytes.len()));
        let n = failed.map_or(bytes.len(), |n| n.min(bytes.len().saturating_sub(1)));
        let done = self.with(|node, now| {
            node.bytes.extend_from_slice(&bytes[..n]);
            node.changed = now;
        });
        done.filter(|()| failed.is_none()).ok_or_else(fault)
    }

    fn truncate(&self, size: u64) -> io::Result<()> {
        self.whole(Op::Truncate, |node, now| {
            node.bytes.truncate(size as usize);
            node.synced = node.synced.min(node.bytes.len());
            node.changed = now;
        })
    }

    fn sync(&self) -> io::Result<()> {
        self.whole(Op::Sync, |node, _| node.synced = node.bytes.len())
    }
}
