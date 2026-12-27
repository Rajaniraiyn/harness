//! What users entered, for all front ends alike: one file, read when the
//! first of them asks. What is entered then is added to its end in the
//! background, one write at a time, so that another hub's lines stay too.

use std::future::poll_fn;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use edit::{HISTORY_HEADER, HISTORY_MAX_BYTES, History};

/// A file longer than this is written anew, without what is forgotten.
const LONG: usize = 2 * HISTORY_MAX_BYTES;

#[derive(Default)]
struct Lines {
    /// `None` until it is read.
    history: Option<History>,
    /// What came before that.
    early: Vec<String>,
    /// What the file lacks. (Until something is entered, only what has to
    /// come first.)
    more: Vec<u8>,
    /// The file is [`LONG`].
    long: bool,
    /// A write is under way.
    writing: bool,
    /// Who waits for it to end.
    waiting: Vec<Waker>,
}

impl Lines {
    /// No write is under way any more.
    fn end(&mut self) {
        self.writing = false;
        self.waiting.drain(..).for_each(Waker::wake);
    }
}

pub(crate) struct Recall {
    fs: Arc<dyn os::Fs>,
    path: PathBuf,
    lines: Mutex<Lines>,
}

impl Recall {
    pub(crate) fn new(fs: Arc<dyn os::Fs>, path: PathBuf) -> Self {
        Self {
            fs,
            path,
            lines: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Lines> {
        // (Nothing panics half way through a change.)
        self.lines.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// All of it, the oldest first.
    pub(crate) async fn lines(self: Arc<Self>) -> Vec<String> {
        if self.lock().history.is_none() {
            let read = self.fs.read(&self.path).await;
            let mut lines = self.lock();
            if lines.history.is_none() {
                lines.more = match &read {
                    Err(e) if e.kind() == ErrorKind::NotFound => HISTORY_HEADER.into(),
                    // (Who wrote it last was cut short.)
                    Ok(b) if b.last().is_some_and(|c| *c != b'\n') => b"\n".into(),
                    _ => Vec::new(),
                };
                let read = read.unwrap_or_default();
                lines.long = read.len() > LONG;
                lines.history = Some(History::from_bytes(&read));
                let early = std::mem::take(&mut lines.early);
                drop(lines);
                for line in early {
                    self.add(line);
                }
            }
        }
        let lines = self.lock();
        let entries = lines.history.iter().flat_map(History::entries);
        entries.map(str::to_owned).collect()
    }

    /// Somebody entered `line`.
    pub(crate) fn add(self: &Arc<Self>, line: String) {
        let mut lines = self.lock();
        let lines = &mut *lines;
        let Some(history) = &mut lines.history else {
            // (Not to be written before the file is read.)
            lines.early.push(line);
            return;
        };
        let Some(entry) = history.push(&line) else {
            return;
        };
        History::encode_entry(entry, &mut lines.more);
        if !std::mem::replace(&mut lines.writing, true) {
            drop(rt::spawn(Arc::clone(self).write()));
        }
    }

    async fn write(self: Arc<Self>) {
        loop {
            let (more, all) = {
                let mut lines = self.lock();
                if lines.more.is_empty() {
                    lines.end();
                    return;
                }
                let all = lines.history.as_ref().filter(|_| lines.long);
                let all = all.map(History::to_bytes);
                (std::mem::take(&mut lines.more), all)
            };
            let done = match all {
                Some(all) => self.fs.write_atomic(&self.path, all).await,
                None => self.fs.append(&self.path, more.clone()).await,
            };
            let mut lines = self.lock();
            if done.is_err() {
                // Best effort: a read-only state directory must not end
                // anything. The next line tries again.
                let later = std::mem::replace(&mut lines.more, more);
                lines.more.extend(later);
                lines.end();
                return;
            }
            lines.long = false;
        }
    }

    /// Until everything is written.
    pub(crate) async fn written(&self) {
        poll_fn(|cx| {
            let mut lines = self.lock();
            if !lines.writing {
                return Poll::Ready(());
            }
            lines.waiting.push(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }
}
