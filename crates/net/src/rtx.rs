//! The slice of [`rt`] this crate uses: every deadline runs on rt's clock
//! (virtual inside a simulation), never `std::time`.

#[cfg(test)]
pub(crate) use rt::run;
pub(crate) use rt::{
    Instant, JoinHandle, Sleep, now, os_callback, sleep_until, spawn_blocking, timeout,
};
