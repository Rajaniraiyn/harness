use std::sync::{Mutex, MutexGuard};

#[inline]
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub const DEFAULT_POLL_BUDGET: u32 = 64;
