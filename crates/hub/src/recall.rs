//! What users entered, for all front ends alike: one file, read when the
//! first of them asks, and written in the background, one write at a time,
//! the newest state last.

use std::future::poll_fn;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

use edit::History;

#[derive(Default)]
struct Lines {
    /// `None` until it is read.
    history: Option<History>,
    /// What came before that.
    early: Vec<String>,
    /// A write is under way,
    writing: bool,
    /// and there is more since it began.
    again: bool,
    /// Who waits for it to end.
    waiting: Vec<Waker>,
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
            let read = read.map_or_else(|_| History::new(), |b| History::from_bytes(&b));
            let mut lines = self.lock();
            if lines.history.is_none() {
                lines.history = Some(read);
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
        let Some(history) = &mut lines.history else {
            // (Not to be written before the file is read.)
            lines.early.push(line);
            return;
        };
        history.push(&line);
        lines.again = true;
        if !std::mem::replace(&mut lines.writing, true) {
            drop(rt::spawn(Arc::clone(self).write()));
        }
    }

    async fn write(self: Arc<Self>) {
        loop {
            let bytes = {
                let mut lines = self.lock();
                match &lines.history {
                    Some(history) if lines.again => {
                        let bytes = history.to_bytes();
                        lines.again = false;
                        bytes
                    }
                    _ => {
                        lines.writing = false;
                        lines.waiting.drain(..).for_each(Waker::wake);
                        return;
                    }
                }
            };
            // Best effort: a read-only state directory must not end anything.
            let _ = self.fs.write_atomic(&self.path, bytes).await;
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
