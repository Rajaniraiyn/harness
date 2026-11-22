//! Test-only helpers shared by the libharness crates. Never shipped (`publish = false`);
//! every library reaches it as a dev-dependency.
//!
//! - [`block_on`] is a thread-park executor that is deliberately not `rt`. The
//!   executor matrix (SPEC §10.4) runs every library under this executor,
//!   under `futures::executor`, and under tokio's multi-thread runtime. A library
//!   that only works with `rt`'s own driver fails here.
//! - [`threads`], [`current_thread_id`] and [`assert_no_new_threads`] are the
//!   thread census. A test takes a census before the work and asserts afterwards
//!   that no thread was added, which checks the "no library thread at idle, while
//!   streaming, or while a tool runs" rule (SPEC §10.4). Linux allows only the
//!   transient `rt::work` threads, so a test that expects them must not use the
//!   assertion while they are alive.

use std::future::Future;
use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

/// Runs `future` to completion on the calling thread.
///
/// The thread parks until the future's waker is called, so waiting costs no CPU.
/// There are no timeouts: a future that is never woken blocks forever.
pub fn block_on<F: Future>(future: F) -> F::Output {
    struct Signal {
        thread: Thread,
        notified: AtomicBool,
    }

    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.notified.store(true, Ordering::Release);
            self.thread.unpark();
        }
    }

    let signal = Arc::new(Signal {
        thread: thread::current(),
        notified: AtomicBool::new(false),
    });
    let waker = Waker::from(Arc::clone(&signal));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        // `swap` clears the flag, so a wake that landed during `poll` is never
        // lost, and a spurious unpark only re-checks the flag.
        while !signal.notified.swap(false, Ordering::Acquire) {
            thread::park();
        }
    }
}

/// Returns the OS thread ids of the current process, sorted ascending.
///
/// # Errors
///
/// Returns an error when the census cannot be read. On platforms without a
/// census it returns [`io::ErrorKind::Unsupported`].
#[cfg(windows)]
pub fn threads() -> io::Result<Vec<u32>> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;

    // SAFETY: GetCurrentProcessId takes no arguments and cannot fail.
    let process = unsafe { GetCurrentProcessId() };
    // SAFETY: with process id 0, TH32CS_SNAPTHREAD snapshots every thread on the system; no pointers are passed.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh snapshot handle that nothing else owns, so OwnedHandle closes it exactly once.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut ids = Vec::new();
    // SAFETY: the snapshot is live for the whole loop, and `entry` is writable with dwSize set.
    let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &raw mut entry) };
    loop {
        if found == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                break;
            }
            return Err(err);
        }
        if entry.th32OwnerProcessID == process {
            ids.push(entry.th32ThreadID);
        }
        // SAFETY: same handle and buffer as the Thread32First call above.
        found = unsafe { Thread32Next(snapshot.as_raw_handle(), &raw mut entry) };
    }
    ids.sort_unstable();
    Ok(ids)
}

/// Returns the OS thread ids of the current process, sorted ascending.
///
/// # Errors
///
/// Returns an error when `/proc/self/task` cannot be read or holds a
/// non-numeric entry.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn threads() -> io::Result<Vec<u32>> {
    use std::fs;

    let mut ids = Vec::new();
    for entry in fs::read_dir("/proc/self/task")? {
        let name = entry?.file_name();
        let id = name
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "non-numeric entry in /proc/self/task",
                )
            })?;
        ids.push(id);
    }
    ids.sort_unstable();
    Ok(ids)
}

/// Returns the OS thread ids of the current process, sorted ascending.
///
/// # Errors
///
/// Always returns [`io::ErrorKind::Unsupported`]: this platform has no census.
#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn threads() -> io::Result<Vec<u32>> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// Returns the OS thread id of the calling thread, in the same numbering as [`threads`].
#[cfg(windows)]
pub fn current_thread_id() -> u32 {
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;

    // SAFETY: GetCurrentThreadId takes no arguments and cannot fail.
    unsafe { GetCurrentThreadId() }
}

/// Returns the OS thread id of the calling thread, in the same numbering as [`threads`].
///
/// Returns 0 when `/proc/thread-self` cannot be read. Linux never assigns thread id 0.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn current_thread_id() -> u32 {
    // `/proc/thread-self` links to `<pid>/task/<tid>`, so its last component is the tid.
    std::fs::read_link("/proc/thread-self")
        .ok()
        .and_then(|path| path.file_name()?.to_str()?.parse::<u32>().ok())
        .unwrap_or(0)
}

/// Returns the OS thread id of the calling thread, in the same numbering as [`threads`].
///
/// Returns 0 on platforms without a census, where [`threads`] is unsupported.
#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn current_thread_id() -> u32 {
    0
}

/// Asserts that the process has no thread that `before` does not list.
///
/// Take `before` with [`threads`] before the work under test. Threads that exited
/// since then are not reported.
///
/// # Panics
///
/// Panics if a thread alive now is missing from `before`, listing the extra ids,
/// or if the census cannot be read (including on platforms without one).
pub fn assert_no_new_threads(before: &[u32], what: &str) {
    let now = threads().expect("thread census must be readable to check for new threads");
    let extra: Vec<u32> = now.into_iter().filter(|id| !before.contains(id)).collect();
    assert!(
        extra.is_empty(),
        "{what}: unexpected threads {extra:?} (before: {before:?})"
    );
}

#[cfg(test)]
mod tests {
    use super::block_on;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};
    use std::thread;

    #[test]
    fn block_on_returns_a_ready_future() {
        assert_eq!(block_on(async { 7 }), 7);
    }

    #[test]
    fn block_on_resumes_when_woken_from_another_thread() {
        struct Shared {
            done: AtomicBool,
            waker: Mutex<Option<Waker>>,
        }

        struct Wait(Arc<Shared>);

        impl Future for Wait {
            type Output = u32;

            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u32> {
                // Store the waker under the lock before the second check, so the
                // thread either sees the waker or the flag is already set.
                let mut slot = self.0.waker.lock().expect("waker lock");
                if self.0.done.load(Ordering::Acquire) {
                    return Poll::Ready(9);
                }
                *slot = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        let shared = Arc::new(Shared {
            done: AtomicBool::new(false),
            waker: Mutex::new(None),
        });
        let other = Arc::clone(&shared);
        let worker = thread::spawn(move || {
            other.done.store(true, Ordering::Release);
            let waker = other.waker.lock().expect("waker lock").take();
            if let Some(waker) = waker {
                waker.wake();
            }
        });
        assert_eq!(block_on(Wait(shared)), 9);
        worker.join().expect("worker thread");
    }

    #[cfg(any(windows, target_os = "linux", target_os = "android"))]
    #[test]
    fn threads_lists_current_and_new_threads_sorted() {
        use super::{current_thread_id, threads};
        use std::sync::mpsc;

        let before = threads().expect("census");
        assert!(before.contains(&current_thread_id()));

        let (id_tx, id_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            id_tx.send(current_thread_id()).expect("send worker id");
            let _ = stop_rx.recv();
        });
        let worker_id = id_rx.recv().expect("worker id");

        let during = threads().expect("census");
        assert!(during.contains(&worker_id));
        assert!(during.contains(&current_thread_id()));
        assert!(during.windows(2).all(|pair| pair[0] < pair[1]));

        stop_tx.send(()).expect("stop worker");
        worker.join().expect("worker thread");
    }

    #[cfg(any(windows, target_os = "linux", target_os = "android"))]
    #[test]
    #[should_panic(expected = "unexpected threads")]
    fn assert_no_new_threads_reports_a_thread_missing_from_before() {
        use super::{assert_no_new_threads, threads};
        use std::sync::mpsc;

        let before = threads().expect("census");
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let _ = stop_rx.recv();
        });
        let result = std::panic::catch_unwind(|| assert_no_new_threads(&before, "test"));
        stop_tx.send(()).expect("stop worker");
        worker.join().expect("worker thread");
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }
}
