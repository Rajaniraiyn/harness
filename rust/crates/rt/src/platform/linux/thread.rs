//! How every worker thread on Linux starts: signals sent to the process then
//! reach only the main thread, which owns the terminal.

use std::io;
use std::thread::JoinHandle;

/// Block every signal but the faults on this thread; returns the mask before.
/// (Miri has no signals.)
fn block_signals() -> libc::sigset_t {
    // SAFETY: an all-zero sigset is a valid value to initialise.
    let mut all: libc::sigset_t = unsafe { std::mem::zeroed() };
    let mut before = all;
    if cfg!(miri) {
        return before;
    }
    // SAFETY: valid out-pointer.
    unsafe { libc::sigfillset(&raw mut all) };
    for own in [
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGILL,
        libc::SIGFPE,
        libc::SIGABRT,
        libc::SIGTRAP,
        libc::SIGSYS,
    ] {
        // SAFETY: valid set pointer.
        unsafe { libc::sigdelset(&raw mut all, own) };
    }
    // SAFETY: valid set pointers.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const all, &raw mut before) };
    before
}

/// Back to the mask [`block_signals`] returned.
fn unblock_signals(before: &libc::sigset_t) {
    if !cfg!(miri) {
        // SAFETY: valid set pointer.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, before, std::ptr::null_mut()) };
    }
}

/// Start a worker thread deaf to signals sent to the process (`kill`, Ctrl+Z,
/// a resize): those are for the main thread, which owns the terminal. Threads
/// it starts itself (libcurl's resolvers) inherit that. Faults and `abort`
/// still raise theirs here (glibc's `abort` would skip a handler for a
/// blocked SIGABRT).
///
/// # Errors
/// The OS refused to start a thread.
pub fn spawn_thread(
    name: &str,
    stack: usize,
    run: impl FnOnce() + Send + 'static,
) -> io::Result<JoinHandle<()>> {
    // Blocked here first: a new thread inherits the mask, so it never has an
    // instant without it. What arrives meanwhile is delivered right after.
    let before = block_signals();
    let started = std::thread::Builder::new()
        .name(name.into())
        .stack_size(stack)
        .spawn(run);
    unblock_signals(&before);
    started
}

#[cfg(all(test, not(loom)))]
mod tests {
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no signal masks")]
    fn workers_do_not_take_the_process_signals() {
        fn blocked() -> [bool; 3] {
            // SAFETY: an all-zero sigset is a valid value to initialise.
            let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
            // SAFETY: query only (null new set).
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &raw mut set) };
            [libc::SIGTERM, libc::SIGTSTP, libc::SIGSEGV].map(|s| {
                // SAFETY: valid set pointer.
                let member = unsafe { libc::sigismember(&raw const set, s) };
                member == 1
            })
        }
        let before = blocked();
        let worker = super::spawn_thread("w", 64 << 10, || {
            assert_eq!(blocked(), [true, true, false]);
        });
        assert_eq!(blocked(), before, "the caller's mask is back");
        worker.unwrap().join().unwrap();
    }
}
