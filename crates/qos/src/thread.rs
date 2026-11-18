//! Per-thread `QoS` class state.

use std::cell::Cell;
use std::io;
use std::marker::PhantomData;
use std::rc::Rc;

use crate::class::Qos;
use crate::platform;

thread_local! {
    /// Last class applied successfully; `None` = unknown (inherited / failed).
    static CURRENT: Cell<Option<Qos>> = const { Cell::new(None) };
}

/// Apply `qos` to the calling thread.
///
/// No-op if `qos` is already the last applied class, or if it is
/// [`Qos::Default`] and the thread still runs with its inherited class (the OS
/// already decides). On error the thread's state is reported as unknown
/// ([`current`] returns `None`).
///
/// # Errors
/// The OS refused the change, e.g. raising priority without privilege on Linux.
pub fn set_current(qos: Qos) -> io::Result<()> {
    set_from(CURRENT.get(), qos)
}

fn set_from(prev: Option<Qos>, qos: Qos) -> io::Result<()> {
    if prev == Some(qos) || (prev.is_none() && qos == Qos::Default) {
        return Ok(());
    }
    let res = platform::apply(prev, qos);
    CURRENT.set(res.is_ok().then_some(qos));
    res
}

/// Last class successfully applied by this crate on the calling thread, or
/// `None` if never set here (inherited from the OS / creator) or the last
/// attempt failed.
#[inline]
pub fn current() -> Option<Qos> {
    CURRENT.get()
}

/// Apply `qos` (best-effort) until the guard drops, then restore the previous
/// class — or [`Qos::Default`] if it was unknown.
pub fn scoped(qos: Qos) -> QosGuard {
    let previous = CURRENT.get();
    // Best-effort by contract: the guard still restores on drop.
    let _ = set_from(previous, qos);
    QosGuard {
        previous,
        _not_send: PhantomData,
    }
}

/// Restores the previous class on drop. `!Send`: the class is per-thread.
#[derive(Debug)]
#[must_use = "if unused, the QoS class is immediately restored"]
pub struct QosGuard {
    previous: Option<Qos>,
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for QosGuard {
    fn drop(&mut self) {
        // Drop can't report errors; failure leaves the state unknown.
        let _ = set_current(self.previous.unwrap_or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_unknown_and_tracks() {
        std::thread::spawn(|| {
            assert_eq!(current(), None, "new threads start unknown");
            // Default on an inherited thread is skipped and stays unknown.
            set_current(Qos::Default).unwrap();
            assert_eq!(current(), None, "Default on unknown is a no-op");
            // Lowering is permitted unprivileged on every backend.
            set_current(Qos::Utility).unwrap();
            assert_eq!(current(), Some(Qos::Utility), "tracks the applied class");
            set_current(Qos::Utility).unwrap();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn guard_restores() {
        std::thread::spawn(|| {
            {
                let _g = scoped(Qos::Background);
                assert_eq!(current(), Some(Qos::Background), "guard applies");
            }
            // Unknown → Default on restore (may fail unprivileged on Linux).
            assert!(
                matches!(current(), Some(Qos::Default) | None),
                "restored to {:?}",
                current()
            );
        })
        .join()
        .unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_background_roundtrip() {
        std::thread::spawn(|| {
            for q in [
                Qos::Background,
                Qos::Default,
                Qos::Background,
                Qos::UserInitiated,
                Qos::UserInteractive,
                Qos::UserInitiated,
                Qos::Default,
            ] {
                set_current(q).unwrap();
                assert_eq!(current(), Some(q), "applied {q:?}");
            }
        })
        .join()
        .unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_process_power() {
        for q in [Qos::Utility, Qos::UserInitiated, Qos::Default] {
            crate::set_process(q).unwrap();
        }
    }
}
