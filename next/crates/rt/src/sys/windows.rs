//! Windows: Thread Pool waits, timers, work and the thread's QoS knobs; the I/O completion
//! path is [`crate::iocp`], built on the helpers here.
//!
//! Every Thread Pool object's context is its boxed callback. Dropping a registration off
//! its callbacks stops it, fences in-flight callbacks (`WaitForThreadpool*Callbacks`) and
//! frees the box. Dropping it *inside its own callback* (a waker that drops the last
//! reference to its task) cannot fence itself: it stops the object at once and hands the
//! fence and the free to a Thread Pool work item ([`retire`]).
//!
//! Timers come in two kinds. The coarse Thread Pool timer rounds up to the system tick
//! (~15.6 ms) and coalesces within the class's window: the only kind for `Background` and
//! `Utility`. Every other class uses a high-resolution waitable timer behind a Thread Pool
//! wait (Windows 10 1803+) for delays under one tick, and `Interactive` always, because an
//! exact timer cannot be rounded to a tick. That timer is created on first use.

use std::{
    cell::Cell,
    ffi::c_void,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    ptr,
    sync::{
        Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::FILETIME,
    System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer, CloseThreadpoolTimer,
        CloseThreadpoolWait, CreateThreadpoolTimer, CreateThreadpoolWait, CreateWaitableTimerExW,
        GetCurrentThread, PTP_CALLBACK_INSTANCE, PTP_TIMER, PTP_WAIT, PTP_WAIT_CALLBACK,
        SetThreadInformation, SetThreadPriority, SetThreadpoolTimer, SetThreadpoolWait,
        SetWaitableTimerEx, THREAD_POWER_THROTTLING_CURRENT_VERSION,
        THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY,
        THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST,
        THREAD_PRIORITY_NORMAL, TIMER_ALL_ACCESS, TP_CALLBACK_ENVIRON_V3,
        TP_CALLBACK_PRIORITY_HIGH, TP_CALLBACK_PRIORITY_LOW, TP_CALLBACK_PRIORITY_NORMAL,
        ThreadPowerThrottling, TrySubmitThreadpoolCallback, WaitForThreadpoolTimerCallbacks,
        WaitForThreadpoolWaitCallbacks,
    },
};

use super::{Callback, Job};
use crate::{Interest, Qos};

pub(crate) type Raw = RawHandle;

/// `InitializeThreadpoolEnvironment` (a header-inline function) plus the class's priority.
pub(crate) fn environment(qos: Qos) -> TP_CALLBACK_ENVIRON_V3 {
    TP_CALLBACK_ENVIRON_V3 {
        Version: 3,
        CallbackPriority: match qos {
            Qos::Interactive | Qos::UserInitiated => TP_CALLBACK_PRIORITY_HIGH,
            Qos::Background | Qos::Utility => TP_CALLBACK_PRIORITY_LOW,
            _ => TP_CALLBACK_PRIORITY_NORMAL,
        },
        Size: size_of::<TP_CALLBACK_ENVIRON_V3>() as u32,
        ..TP_CALLBACK_ENVIRON_V3::default()
    }
}

thread_local! {
    /// The context of the rt callback running on this pool thread, if any.
    static CURRENT: Cell<*const c_void> = const { Cell::new(ptr::null()) };
}

/// Runs `callback` with `context` marked current, so a drop inside it defers its fence.
pub(crate) fn enter(context: *const c_void, callback: impl FnOnce()) {
    let outer = CURRENT.replace(context);
    callback();
    CURRENT.set(outer);
}

/// What a wait's callbacks share: its callback, and whether the wait was dropped. A
/// callback the pool had already queued when the drop stopped the wait must not run user
/// code once the drop returned.
struct WaitCtx {
    stopped: AtomicBool,
    callback: Callback,
}

/// Runs the teardown of an object (fence its callbacks, close it, free its box): now, or,
/// when this thread is inside any rt callback, on a Thread Pool work item. The fence waits
/// for the object's running callbacks, so inline it would deadlock against itself, or
/// against another object's callback that is dropping this callback's own object in turn.
/// The caller stops the object first. If the pool refuses the item the teardown is leaked;
/// the object is never freed under a live callback.
pub(crate) fn retire(teardown: impl FnOnce() + Send + 'static) {
    if CURRENT.get().is_null() {
        return teardown();
    }
    let mut deferred = Deferred(Some(teardown));
    // On refusal `submit` drops the job, and `Deferred` leaks the teardown.
    let _ = submit(
        Qos::Default,
        Box::new(move || {
            if let Some(teardown) = deferred.0.take() {
                teardown();
            }
        }),
    );
}

/// Holds a teardown for the pool; dropped unrun, it leaks the teardown instead of freeing
/// state that a callback may still be using.
struct Deferred<F>(Option<F>);

impl<F> Drop for Deferred<F> {
    fn drop(&mut self) {
        std::mem::forget(self.0.take());
    }
}

/// A Thread Pool wait on one handle.
pub(crate) struct WaitReg {
    wait: PTP_WAIT,
    handle: RawHandle,
    ctx: Option<Box<WaitCtx>>,
}

// SAFETY: the Thread Pool wait APIs are thread-safe; `handle` is owned by the `Wait`
// next to this registration, whose object is `Send + Sync`.
unsafe impl Send for WaitReg {}
// SAFETY: as above; `arm` is the only shared operation and the OS serializes it.
unsafe impl Sync for WaitReg {}

unsafe extern "system" fn on_wait(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    _wait: PTP_WAIT,
    _result: u32,
) {
    // SAFETY: the box is freed only after the wait is stopped and its callbacks fenced.
    let ctx = unsafe { &*context.cast::<WaitCtx>() };
    if !ctx.stopped.load(Ordering::Acquire) {
        enter(context, &ctx.callback);
    }
}

/// Creates a Thread Pool wait whose callback runs `context`.
fn create_wait(
    context: *mut c_void,
    qos: Qos,
    callback: PTP_WAIT_CALLBACK,
) -> io::Result<PTP_WAIT> {
    let env = environment(qos);
    // SAFETY: the callback has the documented signature, `context` stays valid until the
    // wait is closed, and `env` is a valid environment read during the call only.
    let wait = unsafe { CreateThreadpoolWait(callback, context, &raw const env) };
    if wait == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(wait)
}

/// Stops `wait` from queueing callbacks, fences the running ones and closes it.
fn close_wait(wait: PTP_WAIT) {
    // SAFETY: `wait` is open and stopped; off its callbacks, the fence is legal.
    unsafe { WaitForThreadpoolWaitCallbacks(wait, 1) };
    // SAFETY: no callback can run any more; the wait is closed once.
    unsafe { CloseThreadpoolWait(wait) };
}

impl WaitReg {
    pub(crate) fn new(
        handle: RawHandle,
        _interest: Interest,
        qos: Qos,
        callback: Callback,
    ) -> io::Result<Self> {
        let ctx = Box::new(WaitCtx {
            stopped: AtomicBool::new(false),
            callback,
        });
        let wait = create_wait(ptr::from_ref(&*ctx).cast_mut().cast(), qos, Some(on_wait))?;
        Ok(WaitReg {
            wait,
            handle,
            ctx: Some(ctx),
        })
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "one signature on every OS; epoll's re-arm can fail"
    )]
    pub(crate) fn arm(&self) -> io::Result<()> {
        // SAFETY: `wait` is open and `handle` is alive (owned by the enclosing `Wait`).
        unsafe { SetThreadpoolWait(self.wait, self.handle, ptr::null()) };
        Ok(())
    }
}

impl Drop for WaitReg {
    fn drop(&mut self) {
        if let Some(ctx) = self.ctx.take() {
            // A callback already queued sees this and runs nothing.
            ctx.stopped.store(true, Ordering::Release);
            // SAFETY: `wait` is open; a null handle stops waiting, so the handle may close next.
            unsafe { SetThreadpoolWait(self.wait, ptr::null_mut(), ptr::null()) };
            let wait = self.wait;
            retire(move || {
                close_wait(wait);
                drop(ctx);
            });
        }
    }
}

/// Delays under one system tick take the high-resolution path.
const TICK: Duration = Duration::from_micros(15_625);

/// A high-resolution waitable timer and the Thread Pool wait that runs the callback when
/// it expires.
struct Precise {
    wait: PTP_WAIT,
    timer: OwnedHandle,
}

impl Precise {
    /// `None` where the OS has no high-resolution timers (before Windows 10 1803) or
    /// refuses one: the coarse timer then serves every delay.
    fn new(context: *mut c_void, qos: Qos) -> Option<Self> {
        // SAFETY: no name or security attributes; fails cleanly before Windows 10 1803.
        let raw = unsafe {
            CreateWaitableTimerExW(
                ptr::null(),
                ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        if raw.is_null() {
            return None;
        }
        // SAFETY: a fresh handle, owned from here on.
        let timer = unsafe { OwnedHandle::from_raw_handle(raw) };
        let wait = create_wait(context, qos, Some(on_precise)).ok()?;
        Some(Precise { wait, timer })
    }

    /// Expires after `due` (a negative count of 100 ns ticks); false if the OS refused.
    fn set(&self, due: i64) -> bool {
        // No tolerable delay: precision is this path's point. High-resolution timers
        // reject one anyway.
        // SAFETY: a live timer handle; no completion routine.
        let set = unsafe {
            SetWaitableTimerEx(
                self.timer.as_raw_handle(),
                &raw const due,
                0,
                None,
                ptr::null(),
                ptr::null(),
                0,
            )
        };
        if set == 0 {
            return false;
        }
        // SAFETY: a live wait and handle; this replaces any pending wait.
        unsafe { SetThreadpoolWait(self.wait, self.timer.as_raw_handle(), ptr::null()) };
        true
    }

    fn cancel(&self) {
        // SAFETY: a live wait; a null handle stops queueing callbacks.
        unsafe { SetThreadpoolWait(self.wait, ptr::null_mut(), ptr::null()) };
        // SAFETY: a live timer handle; no expiry is left to signal.
        unsafe { CancelWaitableTimer(self.timer.as_raw_handle()) };
    }

    /// Fences the callbacks, closes the wait, then the timer handle drops.
    fn close(self) {
        close_wait(self.wait);
    }
}

/// What a timer's Thread Pool callbacks share, boxed so its address is the callbacks'
/// context. The OS may run a callback early (its clock is the interrupt time, ticked, not
/// QPC) or late from an earlier `set`, so every callback rechecks the armed deadline.
struct TimerCore {
    /// The coarse `PTP_TIMER`, stored once after creation.
    coarse: AtomicIsize,
    qos: Qos,
    precise: OnceLock<Option<Precise>>,
    /// The last `arm` used the high-resolution timer (the coarse one is then disarmed).
    on_precise: AtomicBool,
    /// The armed deadline: `None` once cancelled or fired.
    deadline: Mutex<Option<Instant>>,
    callback: Callback,
}

/// A Thread Pool timer: coarse always, high-resolution when the class and the delay ask.
pub(crate) struct TimerReg {
    core: Option<Box<TimerCore>>,
}

/// Runs the timer behind `context`.
///
/// # Safety
///
/// `context` is a live `TimerCore`, freed only after every callback is fenced.
unsafe fn fire(context: *mut c_void) {
    // SAFETY: the caller guarantees `context` points at a live `TimerCore`.
    let core = unsafe { &*context.cast::<TimerCore>() };
    enter(context, || core.fire());
}

unsafe extern "system" fn on_timer(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    _timer: PTP_TIMER,
) {
    // SAFETY: the box is freed only after the timer is stopped and its callbacks fenced.
    unsafe { fire(context) }
}

unsafe extern "system" fn on_precise(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    _wait: PTP_WAIT,
    _result: u32,
) {
    // SAFETY: as in `on_timer`, for the wait.
    unsafe { fire(context) }
}

impl TimerCore {
    fn context(&self) -> *mut c_void {
        ptr::from_ref(self).cast_mut().cast()
    }

    fn lock(&self) -> MutexGuard<'_, Option<Instant>> {
        self.deadline.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs the user's callback once the deadline has passed. An early fire (clock skew)
    /// or a stale one from an earlier `set` re-arms for the deadline instead.
    fn fire(&self) {
        let mut deadline = self.lock();
        match *deadline {
            Some(at) if Instant::now() < at => self.arm(at),
            Some(_) => {
                *deadline = None;
                drop(deadline);
                (self.callback)();
            }
            None => {}
        }
    }

    /// The high-resolution timer, if this class wants one for `delay` and the OS has it.
    fn precise_for(&self, delay: Duration) -> Option<&Precise> {
        let wanted = match self.qos {
            Qos::Background | Qos::Utility => false,
            Qos::Interactive => true,
            _ => delay < TICK,
        };
        if !wanted {
            return None;
        }
        self.precise
            .get_or_init(|| Precise::new(self.context(), self.qos))
            .as_ref()
    }

    fn arm(&self, at: Instant) {
        let delay = at.saturating_duration_since(Instant::now());
        // A negative due time is relative, in 100 ns ticks; round up so it is never early.
        let ticks = delay.as_nanos().div_ceil(100).clamp(1, i64::MAX as u128) as i64;
        if let Some(precise) = self.precise_for(delay)
            && precise.set(-ticks)
        {
            if !self.on_precise.swap(true, Ordering::Relaxed) {
                self.cancel_coarse();
            }
            return;
        }
        let due = (-ticks).cast_unsigned();
        let due = FILETIME {
            dwLowDateTime: due as u32,
            dwHighDateTime: (due >> 32) as u32,
        };
        let window = self.qos.leeway(delay).as_millis() as u32;
        // SAFETY: the coarse timer is open and `due` is a valid FILETIME for the call.
        unsafe {
            SetThreadpoolTimer(
                self.coarse.load(Ordering::Relaxed),
                &raw const due,
                0,
                window,
            );
        }
        if self.on_precise.swap(false, Ordering::Relaxed)
            && let Some(Some(precise)) = self.precise.get()
        {
            precise.cancel();
        }
    }

    fn cancel_coarse(&self) {
        // SAFETY: the coarse timer is open; a null due time disarms it.
        unsafe { SetThreadpoolTimer(self.coarse.load(Ordering::Relaxed), ptr::null(), 0, 0) };
    }
}

impl TimerReg {
    pub(crate) fn new(qos: Qos, callback: Callback) -> io::Result<Self> {
        let core = Box::new(TimerCore {
            coarse: AtomicIsize::new(0),
            qos,
            precise: OnceLock::new(),
            on_precise: AtomicBool::new(false),
            deadline: Mutex::new(None),
            callback,
        });
        let env = environment(qos);
        // SAFETY: as in `create_wait`; the core outlives the timer.
        let coarse =
            unsafe { CreateThreadpoolTimer(Some(on_timer), core.context(), &raw const env) };
        if coarse == 0 {
            return Err(io::Error::last_os_error());
        }
        core.coarse.store(coarse, Ordering::Relaxed);
        Ok(TimerReg { core: Some(core) })
    }

    fn core(&self) -> &TimerCore {
        // The core is taken only by `drop`.
        self.core.as_deref().expect("a live timer has its core")
    }

    pub(crate) fn set(&self, at: Instant) {
        let core = self.core();
        let mut deadline = core.lock();
        *deadline = Some(at);
        core.arm(at);
    }

    pub(crate) fn cancel(&self) {
        let core = self.core();
        // Held through the disarming, so a concurrent `set` is neither lost nor disarmed.
        let mut deadline = core.lock();
        *deadline = None;
        core.cancel_coarse();
        if let Some(Some(precise)) = core.precise.get() {
            precise.cancel();
        }
        drop(deadline);
    }
}

impl Drop for TimerReg {
    fn drop(&mut self) {
        self.cancel();
        if let Some(mut core) = self.core.take() {
            retire(move || {
                let coarse = core.coarse.load(Ordering::Relaxed);
                // SAFETY: `coarse` is open and stopped; off its callbacks, the fence is legal.
                unsafe { WaitForThreadpoolTimerCallbacks(coarse, 1) };
                // SAFETY: no callback can run any more; the timer is closed once.
                unsafe { CloseThreadpoolTimer(coarse) };
                if let Some(Some(precise)) = core.precise.take() {
                    precise.close();
                }
                drop(core);
            });
        }
    }
}

unsafe extern "system" fn on_work(_instance: PTP_CALLBACK_INSTANCE, context: *mut c_void) {
    // SAFETY: `submit` leaked exactly this box for exactly this one callback.
    let job = unsafe { Box::from_raw(context.cast::<Job>()) };
    job();
}

pub(crate) fn submit(qos: Qos, job: Job) -> io::Result<()> {
    let job = Box::into_raw(Box::new(job));
    let env = environment(qos);
    // SAFETY: the callback has the documented signature and takes ownership of `job`.
    if unsafe { TrySubmitThreadpoolCallback(Some(on_work), job.cast(), &raw const env) } == 0 {
        let error = io::Error::last_os_error();
        // SAFETY: the pool refused the job, so the box is still ours.
        drop(unsafe { Box::from_raw(job) });
        return Err(error);
    }
    Ok(())
}

/// Applies `qos` to the calling thread (the `rt::qos` table): thread priority, and power
/// throttling (EcoQoS for the low classes, HighQoS for the high ones, the OS's choice for
/// `Default`). Callbacks on the Thread Pool get their pool priority from the environment of
/// the object that runs them; this is for threads the embedder owns.
pub(crate) fn set_qos(qos: Qos) -> io::Result<()> {
    let (priority, eco): (THREAD_PRIORITY, Option<bool>) = match qos {
        Qos::Background | Qos::Utility => (THREAD_PRIORITY_BELOW_NORMAL, Some(true)),
        Qos::UserInitiated => (THREAD_PRIORITY_ABOVE_NORMAL, Some(false)),
        Qos::Interactive => (THREAD_PRIORITY_HIGHEST, Some(false)),
        _ => (THREAD_PRIORITY_NORMAL, None),
    };
    // A mask of zero leaves the decision to the OS; otherwise the state bit is EcoQoS.
    let flag = THREAD_POWER_THROTTLING_EXECUTION_SPEED;
    let info = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: if eco.is_some() { flag } else { 0 },
        StateMask: if eco == Some(true) { flag } else { 0 },
    };
    // SAFETY: the pseudo-handle of the calling thread needs no close.
    let thread = unsafe { GetCurrentThread() };
    // SAFETY: `info` matches the class's layout and size.
    let throttled = unsafe {
        SetThreadInformation(
            thread,
            ThreadPowerThrottling,
            (&raw const info).cast(),
            size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if throttled == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid pseudo-handle and a plain integer.
    if unsafe { SetThreadPriority(thread, priority) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
