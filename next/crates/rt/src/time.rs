//! Time: one model. An [`Instant`] in, one coalesced OS timer out.

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use atomic_waker::AtomicWaker;

use crate::{Qos, sys};

/// One OS timer with one deadline: a Thread Pool timer, a GCD timer source, or a timerfd
/// in the epoll set.
///
/// `on_fire` runs on an OS thread at most once per [`set`](Timer::set), no earlier than
/// the deadline and no later than the deadline plus the [`Qos`] coalescing window.
/// `Drop` cancels and waits for an in-flight callback; inside its own callback
/// the wait is deferred until the callback returns.
///
/// On Windows the Thread Pool timer rounds up to the system tick (about 15.6 ms), so the
/// window is honored only by the high-resolution timer that [`Qos::Interactive`] always
/// uses and every other class except [`Qos::Background`] and [`Qos::Utility`] uses for
/// delays under a tick; those two keep the coalescing tick on purpose.
pub struct Timer {
    reg: sys::TimerReg,
}

impl Timer {
    /// Creates a disarmed timer whose callbacks run at the priority of `qos`.
    ///
    /// # Errors
    ///
    /// The OS error from creation. On Linux and Android,
    /// [`Unsupported`](io::ErrorKind::Unsupported) when nobody drives the epoll set.
    pub fn new(qos: Qos, on_fire: impl Fn() + Send + Sync + 'static) -> io::Result<Self> {
        Ok(Timer {
            reg: sys::TimerReg::new(qos, Box::new(on_fire))?,
        })
    }

    /// Moves the one deadline to `at` (a past `at` fires promptly). A fire from an earlier
    /// `set` that races this call is possible, so callbacks recheck [`Instant::now`].
    pub fn set(&self, at: Instant) {
        self.reg.set(at);
    }

    /// Disarms the timer. A callback already running is not waited for.
    pub fn cancel(&self) {
        self.reg.cancel();
    }
}

impl std::fmt::Debug for Timer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Timer").finish_non_exhaustive()
    }
}

/// A future that completes no earlier than its deadline.
///
/// The OS timer is created on the first `Pending` poll, so a `Sleep` that is never
/// polled (or is ready at once) costs nothing. Its leeway is the [`Qos`] window:
/// `delay / 16`, at most 15 ms, zero under 1 ms and for [`Qos::Interactive`].
///
/// # Panics
///
/// Polling panics when the OS refuses a timer. On Linux and Android that includes a
/// process whose epoll set has no driver ([`epoll`](crate::epoll)): fail fast, never hang.
pub struct Sleep {
    deadline: Instant,
    qos: Qos,
    armed: Option<Instant>,
    timer: Option<(Timer, Arc<Fired>)>,
}

#[derive(Default)]
struct Fired {
    waker: AtomicWaker,
    fired: AtomicBool,
}

/// A [`Sleep`] until `deadline`, at [`Qos::Default`].
pub fn sleep_until(deadline: Instant) -> Sleep {
    Sleep {
        deadline,
        qos: Qos::Default,
        armed: None,
        timer: None,
    }
}

/// A [`Sleep`] for `duration` from now (saturating: a huge duration sleeps "forever").
pub fn sleep(duration: Duration) -> Sleep {
    let now = Instant::now();
    // Far enough to never fire, without overflowing `Instant` arithmetic.
    let deadline = now.checked_add(duration).unwrap_or_else(|| far_future(now));
    sleep_until(deadline)
}

fn far_future(now: Instant) -> Instant {
    const CENTURY: Duration = Duration::from_hours(100 * 365 * 24);
    now.checked_add(CENTURY).unwrap_or(now)
}

impl Sleep {
    /// The instant this sleep completes at (or after).
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Moves the deadline, keeping the OS timer (one `set`, no new allocation).
    pub fn reset(self: Pin<&mut Self>, deadline: Instant) {
        let this = self.get_mut();
        this.deadline = deadline;
        this.armed = None;
    }

    /// The class whose coalescing window and callback priority this sleep uses. Takes
    /// effect when the OS timer is created, at the first `Pending` poll.
    #[must_use]
    pub fn with_qos(mut self, qos: Qos) -> Self {
        self.qos = qos;
        self
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if Instant::now() >= this.deadline {
            return Poll::Ready(());
        }
        let (timer, fired) = this.timer.get_or_insert_with(|| {
            let fired = Arc::new(Fired::default());
            let signal = Arc::clone(&fired);
            let timer = Timer::new(this.qos, move || {
                signal.fired.store(true, Ordering::Release);
                signal.waker.wake();
            })
            .unwrap_or_else(|e| panic!("rt::Sleep: the OS refused a timer: {e}"));
            (timer, fired)
        });
        fired.waker.register(cx.waker());
        // An early or stale fire only re-arms; the deadline decides.
        if fired.fired.swap(false, Ordering::AcqRel) || this.armed != Some(this.deadline) {
            timer.set(this.deadline);
            this.armed = Some(this.deadline);
        }
        if Instant::now() >= this.deadline {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl std::fmt::Debug for Sleep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sleep")
            .field("deadline", &self.deadline)
            .field("qos", &self.qos)
            .finish_non_exhaustive()
    }
}
