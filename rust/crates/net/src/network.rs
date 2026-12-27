//! The process-wide network generation: it advances whenever the default
//! network may have changed, and state measured on an earlier one (HTTP/3
//! penalties) is void. Signals are registered lazily and cost no wakeup
//! while nothing changes: Windows address / resume notifications, Linux a
//! new curl connection whose local address differs from the previous one.

use std::sync::atomic::{AtomicU64, Ordering};

static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The current generation.
pub(crate) fn current() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// The same, by one who is to be told when it is over.
pub(crate) fn watched() -> u64 {
    #[cfg(all(windows, not(kani)))]
    crate::platform::watch_network();
    current()
}

/// The default network may have changed.
#[cfg_attr(
    not(any(windows, target_os = "linux", test)),
    expect(dead_code, reason = "only Windows and Linux watch the network")
)]
pub(crate) fn changed() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// Feed a new connection's local address (Linux): a different address of
/// the same family than the previous one means the route changed.
/// Loopback and empty addresses are ignored.
#[cfg_attr(
    not(any(target_os = "linux", test)),
    expect(dead_code, reason = "curl reports local addresses")
)]
pub(crate) fn local_address(ip: &str) {
    static LAST: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    if ip.is_empty() || ip.starts_with("127.") || ip == "::1" {
        return;
    }
    let hash = ip.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    }) | 1;
    let family = usize::from(ip.contains(':'));
    let prev = LAST[family].swap(hash, Ordering::AcqRel);
    if prev != 0 && prev != hash {
        changed();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn address_changes_bump_the_generation() {
        let g = super::current();
        super::local_address("127.0.0.1");
        super::local_address("");
        assert_eq!(super::current(), g, "loopback ignored");
        super::local_address("fe80::1234:1");
        super::local_address("fe80::1234:1");
        super::local_address("fe80::1234:2");
        assert!(super::current() > g);
    }
}
