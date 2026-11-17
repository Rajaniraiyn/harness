//! Futex-based park (no spin by default).

use std::time::Duration;

use crate::park::{NotifyState, Park};

pub struct OsPark {
    notify: NotifyState,
}

impl OsPark {
    pub fn new() -> Self {
        Self {
            notify: NotifyState::default(),
        }
    }
}

impl Default for OsPark {
    fn default() -> Self {
        Self::new()
    }
}

impl Park for OsPark {
    fn park(&self) {
        while !self.notify.take_notification() {
            futex_wait(&self.notify.state, NotifyState::IDLE, None);
        }
    }

    fn park_timeout(&self, duration: Duration) {
        if self.notify.take_notification() {
            return;
        }
        futex_wait(&self.notify.state, NotifyState::IDLE, Some(duration));
        let _ = self.notify.take_notification();
    }

    fn unpark(&self) {
        if self.notify.notify() {
            futex_wake(&self.notify.state);
        }
    }
}

fn futex_wait(addr: &std::sync::atomic::AtomicUsize, expected: usize, timeout: Option<Duration>) {
    let ts = timeout.map(|d| libc::timespec {
        tv_sec: d.as_secs() as libc::time_t,
        tv_nsec: d.subsec_nanos() as libc::c_long,
    });
    let tsp = ts
        .as_ref()
        .map(|t| t as *const libc::timespec)
        .unwrap_or(std::ptr::null());
    // SAFETY: standard FUTEX_WAIT on AtomicUsize storage.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            addr as *const _ as *const u32,
            libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG,
            expected as u32,
            tsp,
        );
    }
}

fn futex_wake(addr: &std::sync::atomic::AtomicUsize) {
    // SAFETY: FUTEX_WAKE one waiter.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            addr as *const _ as *const u32,
            libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG,
            1i32,
        );
    }
}
