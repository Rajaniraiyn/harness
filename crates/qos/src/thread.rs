//! Per-thread class state: what this crate last applied, and whether an
//! OS call is needed for the next request.

use std::cell::Cell;
use std::io;
use std::marker::PhantomData;
use std::rc::Rc;

use crate::class::Qos;
use crate::platform;

/// What this crate knows about the calling thread's class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Never set here: whatever the OS or the creating thread gave it.
    Inherited,
    /// The last change this crate made succeeded.
    Applied(Qos),
    /// The last change failed, possibly halfway (Windows can change the
    /// power hint before its priority call fails; Linux the policy before
    /// the timer slack): the next request runs in full, `Default` included.
    Dirty,
}

impl State {
    /// The class as [`current`] reports it.
    const fn known(self) -> Option<Qos> {
        match self {
            Self::Applied(q) => Some(q),
            Self::Inherited | Self::Dirty => None,
        }
    }
}

thread_local! {
    static STATE: Cell<State> = const { Cell::new(State::Inherited) };
}

/// Apply `qos` to the calling thread.
///
/// Skips the OS call when the class is already applied, and for
/// [`Qos::Default`] on a thread this crate never changed (it already runs
/// at what it inherited). After a failed change every request, `Default`
/// included, runs in full to repair what the failure left.
///
/// # Errors
/// The OS refused the change, e.g. raising priority without privilege on
/// Linux. [`current`] is then `None` until a later change succeeds.
pub fn set_current(qos: Qos) -> io::Result<()> {
    let (state, res) = transition(STATE.get(), qos, platform::apply);
    STATE.set(state);
    res
}

/// The state after asking for `qos` in `state`, calling `apply` (the
/// backend, given the last class it applied) only when needed.
fn transition(
    state: State,
    qos: Qos,
    apply: impl FnOnce(Option<Qos>, Qos) -> io::Result<()>,
) -> (State, io::Result<()>) {
    match state {
        State::Applied(q) if q == qos => (state, Ok(())),
        State::Inherited if qos == Qos::Default => (state, Ok(())),
        _ => match apply(state.known(), qos) {
            Ok(()) => (State::Applied(qos), Ok(())),
            Err(e) => (State::Dirty, Err(e)),
        },
    }
}

/// Last class this crate applied successfully on the calling thread, or
/// `None` if never set here (inherited from the OS or the creator) or the
/// last attempt failed.
#[inline]
pub fn current() -> Option<Qos> {
    STATE.get().known()
}

/// Apply `qos` (best-effort) until the guard drops, then restore what the
/// thread had: the class applied before, or [`Qos::Default`] when it was
/// inherited or unknown. [`QosGuard::restore`] reports whether that worked.
pub fn scoped(qos: Qos) -> QosGuard {
    let previous = STATE.get();
    // Best-effort by contract: the guard still restores on drop.
    let _ = set_current(qos);
    QosGuard {
        previous,
        _not_send: PhantomData,
    }
}

/// Restores the previous class on drop. `!Send`: the class is per-thread.
///
/// Restoring on drop is best-effort: an unprivileged Linux thread may lower
/// its class and then be refused raising it back. Use
/// [`restore`](QosGuard::restore) to see that failure, and a dedicated
/// thread for work whose class cannot be undone.
#[derive(Debug)]
#[must_use = "if unused, the class is restored immediately"]
pub struct QosGuard {
    previous: State,
    _not_send: PhantomData<Rc<()>>,
}

impl QosGuard {
    /// Restore the previous class now.
    ///
    /// # Errors
    /// The OS refused the change back; [`current`] is then `None`.
    pub fn restore(self) -> io::Result<()> {
        let previous = self.previous;
        std::mem::forget(self);
        restore(previous)
    }
}

/// Back to `previous`; nothing to do when nothing changed since.
fn restore(previous: State) -> io::Result<()> {
    if STATE.get() == previous {
        return Ok(());
    }
    set_current(previous.known().unwrap_or_default())
}

impl Drop for QosGuard {
    fn drop(&mut self) {
        // Drop cannot report errors; a failure leaves the state dirty.
        let _ = restore(self.previous);
    }
}

#[cfg(test)]
mod tests {
    use super::{Cell, Qos, State, current, io, scoped, set_current, transition};

    #[test]
    fn starts_unknown_and_tracks() {
        std::thread::spawn(|| {
            assert_eq!(current(), None, "new threads start unknown");
            set_current(Qos::Default).unwrap();
            assert_eq!(current(), None, "Default on an inherited thread is a no-op");
            // Lowering is permitted unprivileged on every backend.
            set_current(Qos::Utility).unwrap();
            assert_eq!(current(), Some(Qos::Utility), "tracks the applied class");
            set_current(Qos::Utility).unwrap();
            assert_eq!(current(), Some(Qos::Utility), "same class again");
        })
        .join()
        .unwrap();
    }

    /// Which requests reach the backend, and what a failure leaves behind.
    #[test]
    fn a_failed_change_is_repaired_by_the_next_request() {
        let calls = Cell::new(0);
        let ok = |_: Option<Qos>, _: Qos| {
            calls.set(calls.get() + 1);
            Ok(())
        };
        let fail = |_: Option<Qos>, _: Qos| Err(io::Error::other("refused"));

        let (s, r) = transition(State::Inherited, Qos::Default, ok);
        assert!(
            r.is_ok() && s == State::Inherited,
            "inherited Default: no call"
        );
        let (s, _) = transition(State::Applied(Qos::Utility), Qos::Utility, ok);
        assert_eq!(s, State::Applied(Qos::Utility), "same class kept");
        assert_eq!(calls.get(), 0, "same class: no call");

        let (s, r) = transition(State::Applied(Qos::Utility), Qos::Default, fail);
        assert!(r.is_err() && s == State::Dirty, "a failure leaves it dirty");
        assert_eq!(s.known(), None, "dirty is reported unknown");
        let mut prev = Some(Qos::Background);
        let (s, r) = transition(s, Qos::Default, |p, _| {
            prev = p;
            Ok(())
        });
        assert!(r.is_ok() && s == State::Applied(Qos::Default), "repaired");
        assert_eq!(prev, None, "the backend is told the class is unknown");
    }

    /// Every (state, request) pair: the backend runs exactly when needed.
    #[test]
    fn transition_table_exhaustive() {
        let states = [State::Inherited, State::Dirty]
            .into_iter()
            .chain(Qos::ALL.map(State::Applied));
        for s in states {
            for q in Qos::ALL {
                for fails in [false, true] {
                    let mut called = false;
                    let (next, r) = transition(s, q, |_, _| {
                        called = true;
                        if fails {
                            Err(io::Error::other("no"))
                        } else {
                            Ok(())
                        }
                    });
                    let skip =
                        s == State::Applied(q) || (s == State::Inherited && q == Qos::Default);
                    assert_eq!(called, !skip, "{s:?} -> {q:?}: backend called iff needed");
                    if skip {
                        assert_eq!(next, s, "skipped request keeps state");
                    } else if fails {
                        assert!(r.is_err() && next == State::Dirty, "failure -> Dirty");
                    } else {
                        assert!(r.is_ok() && next == State::Applied(q), "success -> Applied");
                    }
                }
            }
        }
    }

    #[test]
    fn guard_restores() {
        std::thread::spawn(|| {
            {
                let _g = scoped(Qos::Background);
                assert_eq!(current(), Some(Qos::Background), "guard applies");
            }
            // Inherited -> Default on restore (may fail unprivileged on Linux).
            assert!(
                matches!(current(), Some(Qos::Default) | None),
                "restored to {:?}",
                current()
            );
        })
        .join()
        .unwrap();
        std::thread::spawn(|| {
            set_current(Qos::Utility).unwrap();
            scoped(Qos::Utility).restore().unwrap();
            assert_eq!(
                current(),
                Some(Qos::Utility),
                "a guard that changed nothing keeps"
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
            scoped(Qos::Background).restore().expect("back to Default");
            assert_eq!(current(), Some(Qos::Default), "restored");
        })
        .join()
        .unwrap();
    }
}
