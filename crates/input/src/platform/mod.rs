//! OS backends. Each provides `Term`: raw mode for the life of the value, input
//! [`Event`]s, window size, single-syscall output, and an emergency restore that
//! also runs from the panic hook (the release profile aborts on panic, so `Drop`
//! alone cannot be trusted) and from fatal signals / console control events.
//!
//! `Term::enter` returns `Ok(None)` when the streams are not an interactive
//! terminal it can drive; the editor then falls back to cooked line input.

use crate::keys::KeyEvent;

#[derive(Debug)]
pub(crate) enum Event {
    Key(KeyEvent),
    /// Window size changed.
    Resize,
    #[cfg_attr(not(unix), allow(dead_code))]
    /// Terminal state may have been reset (resumed from a stop): repaint fully.
    Redraw,
    #[cfg_attr(not(unix), allow(dead_code))]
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

#[cfg(not(any(unix, windows)))]
mod unsupported;
#[cfg(not(any(unix, windows)))]
pub(crate) use unsupported::Term;

/// Chain a panic hook that runs `restore` before the previous hook prints.
/// Installed once per process; `restore` must be idempotent and a no-op when the
/// terminal is not raw.
#[cfg(any(unix, windows))]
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
