//! The history file: written in the background, one write at a time, the
//! newest state last.

use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context, Poll};

use edit::History;

pub(crate) struct Saver {
    fs: Arc<dyn os::Fs>,
    path: Option<PathBuf>,
    job: Option<os::BoxFuture<'static, ()>>,
    /// It changed since the job began.
    again: bool,
}

impl Saver {
    /// Without a `path`, nothing is kept.
    pub(crate) fn new(fs: Arc<dyn os::Fs>, path: Option<PathBuf>) -> Self {
        Self {
            fs,
            path,
            job: None,
            again: false,
        }
    }

    /// What was kept.
    pub(crate) async fn load(&self) -> Option<History> {
        let bytes = self.fs.read(self.path.as_ref()?).await.ok()?;
        Some(History::from_bytes(&bytes))
    }

    /// `history` changed. The write starts with the next [`poll`](Self::poll).
    pub(crate) fn save(&mut self, history: &History) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if self.job.is_some() {
            self.again = true;
            return;
        }
        let fs = Arc::clone(&self.fs);
        let bytes = history.to_bytes();
        self.job = Some(Box::pin(async move {
            // Best effort: a read-only state directory must not end the session.
            let _ = fs.write_atomic(&path, bytes).await;
        }));
    }

    /// Ready when everything is written.
    pub(crate) fn poll(&mut self, history: &History, cx: &mut Context<'_>) -> Poll<()> {
        while let Some(job) = &mut self.job {
            std::task::ready!(job.as_mut().poll(cx));
            self.job = None;
            if std::mem::take(&mut self.again) {
                self.save(history);
            }
        }
        Poll::Ready(())
    }
}
