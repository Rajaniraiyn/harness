//! Apple (macOS / iOS / …): GCD queues, timer sources and fd sources via `dispatch2`.

mod gcd;
mod ios;
mod reactor;
mod timer;

use dispatch2::{DispatchQueue, DispatchRetained, GlobalQueueIdentifier};
use qos::Qos;

pub(crate) use gcd::OsScheduler;
pub use ios::{main_queue, run_on_main};
pub(crate) use reactor::{OsIo, OwnedIo, RawIo};
pub(crate) use timer::OsTimer;

/// Process-global concurrent queue for `qos` (shared by tasks, timers and I/O sources).
#[inline]
fn global_queue(qos: Qos) -> DispatchRetained<DispatchQueue> {
    DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(qos.to_dispatch()))
}
