//! OS backends. Each provides `Term`: the terminal, opened once per editor (handles,
//! original modes and type-ahead are kept across lines), plus raw mode for the
//! life of a [`Raw`] guard, input [`Event`]s, window size, single-call output, and
//! an emergency restore that also runs from the panic hook (the release profile
//! aborts on panic, so `Drop` alone cannot be trusted) and from fatal signals /
//! console control events.
//!
//! `Term::open` returns `Ok(None)` when the streams are not an interactive
//! terminal it can drive; the editor then falls back to cooked line input.

#[cfg(not(any(unix, windows)))]
compile_error!("input supports Unix ttys and Windows consoles only");

use std::io;
use std::ops::{Deref, DerefMut};

use crate::keys::KeyEvent;

#[derive(Debug)]
pub(crate) enum Event {
    Key(KeyEvent),
    /// Window size changed.
    Resize,
    /// Terminal state may have been reset (resumed from a stop): repaint fully.
    #[cfg(unix)]
    Redraw,
    /// Input closed (hangup).
    #[cfg(unix)]
    Eof,
}

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::Term;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::Term;

/// Raw mode; dropping it restores the terminal's original modes.
#[derive(Debug)]
pub(crate) struct Raw<'t>(&'t mut Term);

impl Term {
    /// Enter raw mode until the guard drops.
    ///
    /// Fails with `ResourceBusy` while another editor holds the terminal raw.
    pub(crate) fn raw(&mut self) -> io::Result<Raw<'_>> {
        self.enter_raw()?;
        Ok(Raw(self))
    }
}

impl Deref for Raw<'_> {
    type Target = Term;
    fn deref(&self) -> &Term {
        self.0
    }
}

impl DerefMut for Raw<'_> {
    fn deref_mut(&mut self) -> &mut Term {
        self.0
    }
}

impl Drop for Raw<'_> {
    fn drop(&mut self) {
        self.0.leave_raw();
    }
}

/// Chain a panic hook that runs `restore` before the previous hook prints.
/// Installed once per process; `restore` must be idempotent and a no-op when the
/// terminal is not raw.
fn install_panic_hook(restore: fn()) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            prev(info);
        }));
    });
}
