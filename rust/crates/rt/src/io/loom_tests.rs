//! Loom model of sticky readiness: a mark racing a waiter's poll and clear.

use super::{Interest, RegReady, ready_bits};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::task::{Context, Poll, Wake, Waker};

struct Flag(AtomicBool);
impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, SeqCst);
    }
}

/// The OS marks readable while the waiter polls: the waiter either sees the
/// readiness or is woken for it.
#[test]
fn loom_readiness_mark_races_poll() {
    loom::model(|| {
        let cell = loom::sync::Arc::new(RegReady::new(Interest::READABLE));
        let os = loom::sync::Arc::clone(&cell);
        let t = loom::thread::spawn(move || os.mark(ready_bits::READABLE, 0));
        let flag = Arc::new(Flag(AtomicBool::new(false)));
        let w = Waker::from(Arc::clone(&flag));
        let seen = cell
            .poll(&mut Context::from_waker(&w), Interest::READABLE)
            .is_ready();
        t.join().unwrap();
        assert!(seen || flag.0.load(SeqCst), "readiness lost");
    });
}

/// A `WouldBlock` clear racing a new mark never loses the new readiness.
#[test]
fn loom_readiness_clear_races_mark() {
    loom::model(|| {
        let cell = loom::sync::Arc::new(RegReady::new(Interest::READABLE));
        cell.mark(ready_bits::READABLE, 0);
        let Poll::Ready(ev) =
            cell.poll(&mut Context::from_waker(Waker::noop()), Interest::READABLE)
        else {
            panic!("readable");
        };
        let os = loom::sync::Arc::clone(&cell);
        let t = loom::thread::spawn(move || os.mark(ready_bits::READABLE, 0));
        cell.clear(ev);
        t.join().unwrap();
        let after = cell.poll(&mut Context::from_waker(Waker::noop()), Interest::READABLE);
        assert!(
            after.is_ready(),
            "a mark after the snapshot survives the clear"
        );
    });
}
