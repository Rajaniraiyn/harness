//! The same serial timer expiry workload for every runtime and the old child.

use std::future::Future;
use std::time::{Duration, Instant};

/// Arm, await, and measure one 1 ms expiry at a time, inside the runtime.
pub async fn run<F: Future<Output = ()>>(nominal: usize, sleep_until: impl Fn(Instant) -> F) {
    let n = nominal.div_ceil(1000);
    let mut samples = Vec::with_capacity(n);
    let probe = crate::Probe::start();
    for _ in 0..n {
        let deadline = Instant::now() + Duration::from_millis(1);
        sleep_until(deadline).await;
        let elapsed = Instant::now();
        assert!(elapsed >= deadline, "timer woke before its deadline");
        samples.push((elapsed - deadline).as_micros() as u64);
    }
    probe.finish(n);
    crate::report("timer_ops", n as f64);
    crate::percentiles("late_us", &mut samples);
}
