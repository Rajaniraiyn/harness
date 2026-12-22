//! The runtime clock ([`Instant`], [`now`]) and OS entropy ([`random_u64`]).
//!
//! Every runtime has a clock: the real one counts monotonic nanoseconds
//! since the first clock read of the process; the simulator's starts at
//! zero and jumps from timer to timer. Callers never see
//! `std::time::Instant`, so the same code runs on either.

use std::fmt;
use std::ops::{Add, AddAssign, Sub, SubAssign};
use std::sync::OnceLock;
use std::time::Duration;

/// A point on the current runtime's clock: nanoseconds since the runtime's
/// origin (process start for the real runtime, zero for a simulation).
///
/// Arithmetic saturates: `Instant + Duration::MAX` is the far end of the
/// clock (never reached), and subtracting past the origin gives the origin.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Instant(u64);

impl Instant {
    /// The runtime's origin.
    pub const ORIGIN: Self = Self(0);

    /// The instant `d` after the origin (saturating).
    #[inline]
    pub const fn from_origin(d: Duration) -> Self {
        let n = d.as_nanos();
        Self(if n > u64::MAX as u128 {
            u64::MAX
        } else {
            n as u64
        })
    }

    /// Time since the runtime's origin.
    #[inline]
    pub const fn since_origin(self) -> Duration {
        Duration::from_nanos(self.0)
    }

    /// `self - earlier`, or `None` if `earlier` is later.
    #[inline]
    pub const fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
        match self.0.checked_sub(earlier.0) {
            Some(n) => Some(Duration::from_nanos(n)),
            None => None,
        }
    }

    /// `self - earlier`, or zero if `earlier` is later.
    #[inline]
    pub const fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// `self + d`, or `None` past the end of the clock.
    #[inline]
    pub fn checked_add(self, d: Duration) -> Option<Self> {
        u64::try_from(d.as_nanos())
            .ok()
            .and_then(|n| self.0.checked_add(n))
            .map(Self)
    }

    /// Time from `self` to the current clock reading (zero if in the future).
    #[inline]
    pub fn elapsed(self) -> Duration {
        now().saturating_duration_since(self)
    }

    /// Raw nanoseconds since the origin.
    #[inline]
    pub(crate) const fn nanos(self) -> u64 {
        self.0
    }

    /// From raw nanoseconds since the origin.
    #[cfg(test)]
    pub(crate) const fn from_nanos(n: u64) -> Self {
        Self(n)
    }
}

/// Nanoseconds of `d`, saturating at `u64::MAX`.
#[inline]
const fn sat_nanos(d: Duration) -> u64 {
    let n = d.as_nanos();
    if n > u64::MAX as u128 {
        u64::MAX
    } else {
        n as u64
    }
}

impl Add<Duration> for Instant {
    type Output = Self;
    #[inline]
    fn add(self, d: Duration) -> Self {
        Self(self.0.saturating_add(sat_nanos(d)))
    }
}

impl AddAssign<Duration> for Instant {
    #[inline]
    fn add_assign(&mut self, d: Duration) {
        *self = *self + d;
    }
}

impl Sub<Duration> for Instant {
    type Output = Self;
    #[inline]
    fn sub(self, d: Duration) -> Self {
        Self(self.0.saturating_sub(sat_nanos(d)))
    }
}

impl SubAssign<Duration> for Instant {
    #[inline]
    fn sub_assign(&mut self, d: Duration) {
        *self = *self - d;
    }
}

impl fmt::Debug for Instant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Instant({:?})", self.since_origin())
    }
}

/// The current runtime's clock: the simulator's inside
/// [`Sim::block_on`](crate::sim::Sim::block_on), else the real one.
#[inline]
pub fn now() -> Instant {
    #[cfg(feature = "sim")]
    if let Some(t) = crate::sim::now() {
        return t;
    }
    real_now()
}

/// The real monotonic clock (`CLOCK_MONOTONIC` / `QueryPerformanceCounter`
/// / `mach_absolute_time` via std): suspend time does not count.
#[inline]
pub(crate) fn real_now() -> Instant {
    Instant(sat_nanos(origin().elapsed()))
}

/// The real clock's origin, read once.
fn origin() -> std::time::Instant {
    static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    *ORIGIN.get_or_init(std::time::Instant::now)
}

/// 64 random bits: OS entropy, or the simulation's seeded stream inside
/// [`Sim::block_on`](crate::sim::Sim::block_on).
///
/// # Panics
/// If the OS entropy source fails (it does not on supported systems).
#[inline]
pub fn random_u64() -> u64 {
    #[cfg(feature = "sim")]
    if let Some(n) = crate::sim::random() {
        return n;
    }
    os_random()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn os_random() -> u64 {
    let mut b = [0u8; 8];
    let mut got = 0;
    while got < b.len() {
        match rustix::rand::getrandom(&mut b[got..], rustix::rand::GetRandomFlags::empty()) {
            Ok(n) => got += n,
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => panic!("rt: getrandom failed: {e}"),
        }
    }
    u64::from_ne_bytes(b)
}

#[cfg(target_vendor = "apple")]
fn os_random() -> u64 {
    #[link(name = "System", kind = "dylib")]
    unsafe extern "C" {
        fn arc4random_buf(buf: *mut core::ffi::c_void, nbytes: usize);
    }
    let mut n = 0u64;
    // SAFETY: writes exactly 8 bytes into `n`; cannot fail.
    unsafe { arc4random_buf((&raw mut n).cast(), size_of::<u64>()) };
    n
}

#[cfg(windows)]
fn os_random() -> u64 {
    let mut b = [0u8; 8];
    // SAFETY: writes exactly `b.len()` bytes into `b`.
    let ok =
        unsafe { windows_sys::Win32::Security::Cryptography::ProcessPrng(b.as_mut_ptr(), b.len()) };
    assert!(ok != 0, "rt: ProcessPrng failed");
    u64::from_ne_bytes(b)
}

#[cfg(test)]
mod tests {
    use super::{Duration, Instant, random_u64, real_now};

    #[test]
    fn arithmetic_saturates() {
        let t = Instant::from_origin(Duration::from_secs(1));
        assert_eq!(t + Duration::MAX, Instant::from_nanos(u64::MAX), "far end");
        assert_eq!(t - Duration::from_secs(5), Instant::ORIGIN, "origin");
        assert_eq!(
            t.checked_duration_since(t + Duration::from_nanos(1)),
            None,
            "earlier"
        );
        assert_eq!(
            (t + Duration::from_millis(3)).saturating_duration_since(t),
            Duration::from_millis(3)
        );
        assert_eq!(t.checked_add(Duration::MAX), None, "past the end");
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS clock")]
    fn real_clock_is_monotone() {
        let a = real_now();
        let b = real_now();
        assert!(b >= a, "monotone");
    }

    #[test]
    #[cfg_attr(miri, ignore = "OS entropy")]
    fn entropy_varies() {
        let xs: Vec<u64> = (0..4).map(|_| random_u64()).collect();
        assert!(xs.windows(2).any(|w| w[0] != w[1]), "random: {xs:?}");
    }
}
