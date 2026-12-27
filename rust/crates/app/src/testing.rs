//! Test doubles: a scripted terminal over a
//! [`screen::Screen`] and an in-memory [`os::Fs`]. Small on purpose: the
//! `sim` crate builds the full world (typist jitter, short writes, faults);
//! these are enough for end-to-end tests of [`run`](crate::run).

use std::collections::{BTreeMap, VecDeque};
use std::future::Future as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use os::{BoxFuture, Meta, Modes, Size, TermEvent, Terminal};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the terminal saw, shared with the test.
#[derive(Debug)]
pub(crate) struct Seen {
    /// The screen model fed with every write.
    pub(crate) screen: screen::Screen,
    /// What the screen showed as each event of the script came.
    pub(crate) shots: Vec<String>,
    /// Every byte written, in order.
    pub(crate) bytes: Vec<u8>,
    /// Raw mode is on.
    pub(crate) raw: bool,
    /// `Modes` passed to the last `enter_raw`.
    pub(crate) modes: Modes,
    /// How many times the app suspended.
    pub(crate) suspends: u32,
}

/// A terminal that replays a script of events (each after a delay on the
/// runtime's clock, so virtual time under `rt::sim`) and renders writes
/// into a [`screen::Screen`]. After the script it reports
/// [`TermEvent::Closed`].
#[derive(Debug)]
pub(crate) struct ScriptTerm {
    seen: Arc<Mutex<Seen>>,
    script: VecDeque<(Duration, TermEvent)>,
    wait: Option<rt::Sleep>,
    interactive: bool,
    /// Ctrl+Z can stop the session, as on Unix.
    pub(crate) job_control: bool,
    /// Reports 0×0, as a pty nobody sized does.
    sizeless: bool,
}

impl ScriptTerm {
    /// An interactive terminal of `cols × rows`.
    pub(crate) fn new(cols: usize, rows: usize) -> Self {
        Self {
            seen: Arc::new(Mutex::new(Seen {
                screen: screen::Screen::new(cols, rows),
                shots: Vec::new(),
                bytes: Vec::new(),
                raw: false,
                modes: Modes::default(),
                suspends: 0,
            })),
            script: VecDeque::new(),
            wait: None,
            interactive: true,
            job_control: true,
            sizeless: false,
        }
    }

    /// A terminal that does not know its size (it wraps at 80×24).
    pub(crate) fn sizeless() -> Self {
        let mut t = Self::new(80, 24);
        t.sizeless = true;
        t
    }

    /// Not a terminal (piped stdin / stdout): size 0×0, writes still recorded.
    pub(crate) fn piped() -> Self {
        let mut t = Self::new(80, 24);
        t.interactive = false;
        t
    }

    /// The shared record of what was written.
    pub(crate) fn seen(&self) -> Arc<Mutex<Seen>> {
        Arc::clone(&self.seen)
    }

    /// Deliver `ev` `after` the previous event.
    #[must_use]
    pub(crate) fn then(mut self, after: Duration, ev: TermEvent) -> Self {
        self.script.push_back((after, ev));
        self
    }

    /// Type `text` one byte-event per character, `gap` apart.
    #[must_use]
    pub(crate) fn typed(mut self, gap: Duration, text: &str) -> Self {
        for c in text.chars() {
            let mut b = [0; 4];
            self.script.push_back((
                gap,
                TermEvent::Bytes(c.encode_utf8(&mut b).as_bytes().to_vec()),
            ));
        }
        self
    }

    /// Send `bytes` as one event `after` the previous one.
    #[must_use]
    pub(crate) fn bytes(self, after: Duration, bytes: &[u8]) -> Self {
        self.then(after, TermEvent::Bytes(bytes.to_vec()))
    }
}

impl Terminal for ScriptTerm {
    fn is_interactive(&self) -> bool {
        self.interactive
    }

    fn size(&self) -> Size {
        if !self.interactive || self.sizeless {
            return Size::FALLBACK;
        }
        let (cols, rows) = lock(&self.seen).screen.size();
        Size::new(cols as u16, rows as u16)
    }

    fn enter_raw(&mut self, modes: Modes) -> io::Result<()> {
        let mut s = lock(&self.seen);
        if !s.raw {
            s.raw = true;
            s.screen.feed(modes.enable);
            s.bytes.extend_from_slice(modes.enable);
            s.modes = modes;
        }
        Ok(())
    }

    fn leave_raw(&mut self) -> io::Result<()> {
        let mut s = lock(&self.seen);
        if s.raw {
            s.raw = false;
            let restore = s.modes.restore;
            s.screen.feed(restore);
            s.bytes.extend_from_slice(restore);
        }
        Ok(())
    }

    fn has_job_control(&self) -> bool {
        self.job_control
    }

    fn suspend(&mut self) -> io::Result<()> {
        lock(&self.seen).suspends += 1;
        self.script.push_front((Duration::ZERO, TermEvent::Resumed));
        Ok(())
    }

    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<TermEvent>> {
        let Some(&(after, _)) = self.script.front() else {
            return Poll::Ready(Ok(TermEvent::Closed));
        };
        let wait = self.wait.get_or_insert_with(|| rt::sleep(after));
        if std::pin::Pin::new(wait).poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.wait = None;
        let Some((_, ev)) = self.script.pop_front() else {
            return Poll::Ready(Ok(TermEvent::Closed));
        };
        let mut seen = lock(&self.seen);
        let rows = 0..seen.screen.size().1;
        let shot = rows
            .map(|r| seen.screen.row_text(r))
            .collect::<Vec<_>>()
            .join("\n");
        seen.shots.push(shot);
        if let TermEvent::Resize(s) = &ev {
            seen.screen
                .resize(usize::from(s.cols.get()), usize::from(s.rows.get()));
        }
        Poll::Ready(Ok(ev))
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut s = lock(&self.seen);
        s.screen.feed(bytes);
        s.bytes.extend_from_slice(bytes);
        Ok(())
    }
}

/// An in-memory filesystem: files by absolute path; directories are the
/// ancestors of files. Every write bumps a counter used as the mtime.
#[derive(Debug, Default)]
pub(crate) struct MemFs {
    files: Mutex<BTreeMap<PathBuf, (Vec<u8>, u128)>>,
    clock: Mutex<u128>,
}

impl MemFs {
    /// An empty filesystem.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Create or replace a file.
    pub(crate) fn insert(&self, path: impl Into<PathBuf>, bytes: impl Into<Vec<u8>>) {
        let t = {
            let mut c = lock(&self.clock);
            *c += 1;
            *c
        };
        lock(&self.files).insert(path.into(), (bytes.into(), t));
    }

    /// A file's contents.
    pub(crate) fn get(&self, path: impl AsRef<Path>) -> Option<Vec<u8>> {
        lock(&self.files).get(path.as_ref()).map(|(b, _)| b.clone())
    }

    fn meta(&self, path: &Path) -> io::Result<Meta> {
        let files = lock(&self.files);
        if let Some((b, t)) = files.get(path) {
            return Ok(Meta {
                len: b.len() as u64,
                modified_ns: Some(*t),
                is_dir: false,
            });
        }
        if files.keys().any(|k| k.starts_with(path)) {
            return Ok(Meta {
                len: 0,
                modified_ns: None,
                is_dir: true,
            });
        }
        Err(io::ErrorKind::NotFound.into())
    }
}

impl os::Fs for MemFs {
    fn read<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<Vec<u8>>> {
        let r = self.get(path).ok_or_else(|| io::ErrorKind::NotFound.into());
        Box::pin(std::future::ready(r))
    }

    fn metadata<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<Meta>> {
        Box::pin(std::future::ready(self.meta(path)))
    }

    fn write_atomic<'a>(&'a self, path: &'a Path, bytes: Vec<u8>) -> BoxFuture<'a, io::Result<()>> {
        self.insert(path, bytes);
        Box::pin(std::future::ready(Ok(())))
    }

    fn append<'a>(&'a self, path: &'a Path, bytes: Vec<u8>) -> BoxFuture<'a, io::Result<()>> {
        let before = self.get(path).unwrap_or_default();
        self.write_atomic(path, [before, bytes].concat())
    }
}
