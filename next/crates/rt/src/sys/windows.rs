//! Windows: Thread Pool waits, timers and work. Phase 0 minimal; U1 adds the high-resolution
//! timer, EcoQoS / HighQoS and the I/O completion path.
//!
//! Every Thread Pool object's context is its boxed callback. Dropping a registration off
//! its callbacks stops it, fences in-flight callbacks (`WaitForThreadpool*Callbacks`) and
//! frees the box. Dropping it *inside its own callback* (a waker that drops the last
//! reference to its task) cannot fence itself: it stops the object at once and hands the
//! fence and the free to a Thread Pool work item.

use std::{cell::Cell, ffi::c_void, io, os::windows::io::RawHandle, ptr, time::Instant};

use windows_sys::Win32::{
    Foundation::FILETIME,
    System::Threading::{
        CloseThreadpoolTimer, CloseThreadpoolWait, CreateThreadpoolTimer, CreateThreadpoolWait,
        PTP_CALLBACK_INSTANCE, PTP_TIMER, PTP_WAIT, SetThreadpoolTimer, SetThreadpoolWait,
        TP_CALLBACK_ENVIRON_V3, TP_CALLBACK_PRIORITY_HIGH, TP_CALLBACK_PRIORITY_LOW,
        TP_CALLBACK_PRIORITY_NORMAL, TrySubmitThreadpoolCallback, WaitForThreadpoolTimerCallbacks,
        WaitForThreadpoolWaitCallbacks,
    },
};

use super::{Callback, Job};
use crate::{Interest, Qos};

pub(crate) type Raw = RawHandle;

/// `InitializeThreadpoolEnvironment` (a header-inline function) plus the class's priority.
fn environment(qos: Qos) -> TP_CALLBACK_ENVIRON_V3 {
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

/// The context pointer of a Thread Pool object: a thin pointer to its boxed callback.
fn context(callback: &Callback) -> *mut c_void {
    ptr::from_ref(callback).cast_mut().cast()
}

/// Runs the callback behind `context`, marking it current so a drop inside it defers.
///
/// # Safety
///
/// `context` came from [`context`] and its box outlives every callback of the object.
unsafe fn run(context: *mut c_void) {
    // SAFETY: the caller guarantees `context` points at a live `Callback`.
    let callback = unsafe { &*context.cast::<Callback>() };
    let outer = CURRENT.replace(context.cast_const());
    callback();
    CURRENT.set(outer);
}

/// Whether this thread is inside the callback of the object whose context is `callback`.
fn in_own_callback(callback: &Callback) -> bool {
    CURRENT.get() == context(callback).cast_const()
}

/// The deferred half of a drop inside its own callback: fence, close, free.
enum Teardown {
    Wait(PTP_WAIT, Box<Callback>),
    Timer(PTP_TIMER, Box<Callback>),
}

impl Teardown {
    fn callback(&self) -> &Callback {
        match self {
            Teardown::Wait(_, callback) | Teardown::Timer(_, callback) => callback,
        }
    }

    fn run(self) {
        match self {
            Teardown::Wait(wait, callback) => {
                // SAFETY: `wait` is open and stopped; off its callbacks, the fence is legal.
                unsafe { WaitForThreadpoolWaitCallbacks(wait, 1) };
                // SAFETY: no callback can run any more; the wait is closed once.
                unsafe { CloseThreadpoolWait(wait) };
                drop(callback);
            }
            Teardown::Timer(timer, callback) => {
                // SAFETY: as above, for the timer.
                unsafe { WaitForThreadpoolTimerCallbacks(timer, 1) };
                // SAFETY: as above.
                unsafe { CloseThreadpoolTimer(timer) };
                drop(callback);
            }
        }
    }

    /// Inside the object's own callback the fence would wait for itself: run it on a pool
    /// work item instead. If the pool refuses the item, the object and its box leak; they
    /// are never freed under a live callback.
    fn defer(self) {
        let mut deferred = Deferred(Some(self));
        // On refusal `submit` drops the job, and `Deferred` leaks the teardown.
        let _ = submit(
            Qos::Default,
            Box::new(move || {
                if let Some(teardown) = deferred.0.take() {
                    teardown.run();
                }
            }),
        );
    }
}

/// Runs its teardown on the pool; dropped unrun, it leaks the teardown instead of freeing
/// a callback box that may still be executing.
struct Deferred(Option<Teardown>);

impl Drop for Deferred {
    fn drop(&mut self) {
        std::mem::forget(self.0.take());
    }
}

// SAFETY: the Thread Pool handles are usable from any thread; the callback is Send + Sync.
unsafe impl Send for Teardown {}

/// A Thread Pool wait on one handle.
pub(crate) struct WaitReg {
    wait: PTP_WAIT,
    handle: RawHandle,
    callback: Option<Box<Callback>>,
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
    unsafe { run(context) }
}

impl WaitReg {
    pub(crate) fn new(
        handle: RawHandle,
        _interest: Interest,
        qos: Qos,
        callback: Callback,
    ) -> io::Result<Self> {
        let callback = Box::new(callback);
        let env = environment(qos);
        // SAFETY: the callback has the documented signature, `context` stays valid until
        // the wait is closed, and `env` is a valid environment read during the call only.
        let wait =
            unsafe { CreateThreadpoolWait(Some(on_wait), context(&callback), &raw const env) };
        if wait == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(WaitReg {
            wait,
            handle,
            callback: Some(callback),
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
        // SAFETY: `wait` is open; a null handle stops waiting, so the handle may close next.
        unsafe { SetThreadpoolWait(self.wait, ptr::null_mut(), ptr::null()) };
        if let Some(callback) = self.callback.take() {
            let teardown = Teardown::Wait(self.wait, callback);
            if in_own_callback(teardown.callback()) {
                teardown.defer();
            } else {
                teardown.run();
            }
        }
    }
}

/// A Thread Pool timer.
pub(crate) struct TimerReg {
    timer: PTP_TIMER,
    qos: Qos,
    callback: Option<Box<Callback>>,
}

unsafe extern "system" fn on_timer(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    _timer: PTP_TIMER,
) {
    // SAFETY: the box is freed only after the timer is stopped and its callbacks fenced.
    unsafe { run(context) }
}

impl TimerReg {
    pub(crate) fn new(qos: Qos, callback: Callback) -> io::Result<Self> {
        let callback = Box::new(callback);
        let env = environment(qos);
        // SAFETY: as in `WaitReg::new`.
        let timer =
            unsafe { CreateThreadpoolTimer(Some(on_timer), context(&callback), &raw const env) };
        if timer == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(TimerReg {
            timer,
            qos,
            callback: Some(callback),
        })
    }

    pub(crate) fn set(&self, at: Instant) {
        let delay = at.saturating_duration_since(Instant::now());
        // A negative due time is relative, in 100 ns ticks; round up so it is never early.
        let ticks = delay.as_nanos().div_ceil(100).clamp(1, i64::MAX as u128) as i64;
        let due = (-ticks).cast_unsigned();
        let due = FILETIME {
            dwLowDateTime: due as u32,
            dwHighDateTime: (due >> 32) as u32,
        };
        let window = self.qos.leeway(delay).as_millis() as u32;
        // SAFETY: `timer` is open and `due` is a valid FILETIME for the call.
        unsafe { SetThreadpoolTimer(self.timer, &raw const due, 0, window) };
    }

    pub(crate) fn cancel(&self) {
        // SAFETY: `timer` is open; a null due time disarms it.
        unsafe { SetThreadpoolTimer(self.timer, ptr::null(), 0, 0) };
    }
}

impl Drop for TimerReg {
    fn drop(&mut self) {
        self.cancel();
        if let Some(callback) = self.callback.take() {
            let teardown = Teardown::Timer(self.timer, callback);
            if in_own_callback(teardown.callback()) {
                teardown.defer();
            } else {
                teardown.run();
            }
        }
    }
}

// SAFETY: the Thread Pool timer APIs are thread-safe; the callback is `Send + Sync`.
unsafe impl Send for TimerReg {}
// SAFETY: as above.
unsafe impl Sync for TimerReg {}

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

/// Applies `qos` to the calling thread (the `rt::qos` table).
pub(crate) fn set_qos(qos: Qos) -> io::Result<()> {
    todo!("U1: the per-OS knob table")
}
