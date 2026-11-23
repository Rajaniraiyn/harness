//! Quality of service: one class per OS object or job, mapped to each OS's own knobs.
//!
//! | Class | Windows | Apple | Linux / Android |
//! |---|---|---|---|
//! | `Background` | EcoQoS, `TP_CALLBACK_PRIORITY_LOW`, wide timer windows | `QOS_CLASS_BACKGROUND` | `SCHED_IDLE`, wide timer slack |
//! | `Utility` | EcoQoS, `TP_CALLBACK_PRIORITY_LOW` | `QOS_CLASS_UTILITY` | nice 10 |
//! | `Default` | `TP_CALLBACK_PRIORITY_NORMAL` | `QOS_CLASS_DEFAULT` | nice 0 |
//! | `UserInitiated` | HighQoS, `TP_CALLBACK_PRIORITY_HIGH` | `QOS_CLASS_USER_INITIATED` | nice 0, timer slack 1 µs |
//! | `Interactive` | HighQoS, `TP_CALLBACK_PRIORITY_HIGH`, exact timers | `QOS_CLASS_USER_INTERACTIVE` | nice 0, timer slack 1 µs |
//!
//! Every primitive takes its class at creation ([`Wait::new`](crate::Wait::new),
//! [`Timer::new`](crate::Timer::new), [`work`](crate::work)); [`set_current`] is for
//! threads the embedder owns.

/// How urgent work is, from the user's point of view: decides priority, power and timer
/// coalescing on every OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[non_exhaustive]
pub enum Qos {
    /// Work the user does not wait for (indexing, prefetch): lowest power.
    Background,
    /// Long work the user knows about (downloads, tool runs).
    Utility,
    /// The default class.
    #[default]
    Default,
    /// Work the user just asked for and is waiting on (a request, a turn).
    UserInitiated,
    /// Work on the interaction path (keystrokes, repaint): lowest latency.
    Interactive,
}

impl Qos {
    /// The timer coalescing window for a delay: `delay / 16`, at most 15 ms, and zero for
    /// delays under 1 ms or for [`Qos::Interactive`]. A timer fires no earlier than its
    /// deadline and no later than deadline + window.
    #[cfg_attr(
        all(target_vendor = "apple", not(test)),
        expect(dead_code, reason = "U3 applies it as the GCD leeway")
    )]
    pub(crate) fn leeway(self, delay: std::time::Duration) -> std::time::Duration {
        const MAX: std::time::Duration = std::time::Duration::from_millis(15);
        if matches!(self, Qos::Interactive) || delay.as_millis() < 1 {
            return std::time::Duration::ZERO;
        }
        (delay / 16).min(MAX)
    }
}

/// Applies `qos` to the calling thread through the per-OS knob table above.
///
/// # Errors
///
/// The OS error when a knob cannot be applied (for example `SCHED_IDLE` under a seccomp
/// filter); the thread keeps its previous class.
pub fn set_current(qos: Qos) -> std::io::Result<()> {
    crate::sys::set_qos(qos)?;
    CURRENT.set(qos);
    Ok(())
}

/// The class last applied to the calling thread with [`set_current`] ([`Qos::Default`]
/// for a thread that never set one).
pub fn current() -> Qos {
    CURRENT.get()
}

/// Runs `f` with the calling thread at `qos`, restoring the previous class on exit, also
/// on unwind. A knob that cannot be applied leaves the class unchanged (best effort).
///
/// On Linux and Android, lowering is one-way for an unprivileged thread: raising nice or
/// leaving `SCHED_IDLE` needs `CAP_SYS_NICE` (or `RLIMIT_NICE`), so the restore fails with
/// `EPERM` and the thread keeps the lower class, which [`current`] then reports. Lower a
/// thread you own for good, or run lowered work as [`work`](crate::work) with its class.
pub fn scoped<R>(qos: Qos, f: impl FnOnce() -> R) -> R {
    /// Puts the previous class back on drop, so an unwind restores it too.
    struct Restore(Qos);
    impl Drop for Restore {
        fn drop(&mut self) {
            if current() != self.0 {
                // Best effort: the class that was applied before can be applied again.
                let _ = set_current(self.0);
            }
        }
    }
    let _restore = Restore(current());
    if current() != qos {
        // Best effort by contract: a refused knob leaves the class as it was.
        let _ = set_current(qos);
    }
    f()
}

thread_local! {
    /// The class last applied to this thread with [`set_current`].
    static CURRENT: std::cell::Cell<Qos> = const { std::cell::Cell::new(Qos::Default) };
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::Qos;

    #[test]
    fn leeway_follows_the_window_rule() {
        let ms = Duration::from_millis;
        assert_eq!(
            Qos::Default.leeway(Duration::from_micros(900)),
            Duration::ZERO,
            "sub-ms"
        );
        assert_eq!(Qos::Default.leeway(ms(160)), ms(10), "delay / 16");
        assert_eq!(
            Qos::Background.leeway(ms(10_000)),
            ms(15),
            "capped at 15 ms"
        );
        assert_eq!(
            Qos::Interactive.leeway(ms(10_000)),
            Duration::ZERO,
            "interactive is exact"
        );
    }
}
