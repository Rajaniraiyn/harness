//! Executor-agnostic synchronization primitives.

pub use crate::waker::AtomicWaker;

pub mod oneshot {
    //! Single-value channel whose sender completes through `&self`.
    //!
    //! Built for FFI callbacks: put the [`Sender`] in the callback context and
    //! call [`Sender::complete`] from whichever callback finishes first, no
    //! `Mutex<Option<Sender>>`. Dropping the sender uncompleted resolves the
    //! [`Receiver`] with [`Cancelled`].

    use std::fmt;
    use std::future::Future;
    use std::mem::MaybeUninit;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::task::{Context, Poll};

    use crate::loom::{AtomicU8, UnsafeCell};
    use crate::waker::AtomicWaker;

    const EMPTY: u8 = 0;
    const WRITING: u8 = 1;
    const FULL: u8 = 2;
    const CANCELLED: u8 = 3;
    const TAKEN: u8 = 4;

    struct Inner<T> {
        state: AtomicU8,
        value: UnsafeCell<MaybeUninit<T>>,
        waker: AtomicWaker,
    }

    // SAFETY: `value` is written once by the `EMPTY → WRITING` winner and read
    // once by the receiver after observing `FULL` (Release / Acquire).
    unsafe impl<T: Send> Send for Inner<T> {}
    // SAFETY: as above.
    unsafe impl<T: Send> Sync for Inner<T> {}

    impl<T> Drop for Inner<T> {
        fn drop(&mut self) {
            if self.state.load(Ordering::Acquire) == FULL {
                self.value.with_mut(|v| {
                    // SAFETY: we are the last owner: exclusive access.
                    let v = unsafe { &mut *v };
                    // SAFETY: FULL means initialized and not yet taken.
                    unsafe { v.assume_init_drop() };
                });
            }
        }
    }

    /// Completing half. Not `Clone`: drop means "no value is coming".
    pub struct Sender<T> {
        inner: Arc<Inner<T>>,
    }

    /// Receiving half: a future of the value.
    #[must_use = "futures do nothing unless you `.await` or poll them"]
    pub struct Receiver<T> {
        inner: Arc<Inner<T>>,
    }

    /// The sender was dropped without completing.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Cancelled;

    impl fmt::Display for Cancelled {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("oneshot sender dropped without a value")
        }
    }

    impl std::error::Error for Cancelled {}

    /// A connected sender / receiver pair (one allocation).
    pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
        let inner = Arc::new(Inner {
            state: AtomicU8::new(EMPTY),
            value: UnsafeCell::new(MaybeUninit::uninit()),
            waker: AtomicWaker::new(),
        });
        let rx = Receiver {
            inner: Arc::clone(&inner),
        };
        (Sender { inner }, rx)
    }

    impl<T> Sender<T> {
        /// Deliver `value` if nothing was delivered yet.
        ///
        /// # Errors
        /// Hands `value` back when the channel was already completed.
        pub fn complete(&self, value: T) -> Result<(), T> {
            let i = &*self.inner;
            if i.state
                .compare_exchange(EMPTY, WRITING, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                return Err(value);
            }
            // SAFETY: we won EMPTY → WRITING: sole writer, no reader yet.
            i.value.with_mut(|v| unsafe { (*v).write(value) });
            i.state.store(FULL, Ordering::Release);
            i.waker.wake();
            Ok(())
        }

        /// `true` once a [`complete`](Self::complete) call won (its value may
        /// still be on its way to the receiver).
        pub fn is_completed(&self) -> bool {
            self.inner.state.load(Ordering::Acquire) != EMPTY
        }

        /// `true` once the [`Receiver`] was dropped: nobody waits for a value
        /// any more, so the work that would produce it can be skipped.
        /// Neither half is `Clone`, so the channel's count falls to this
        /// sender's alone exactly when the receiver went.
        #[must_use]
        pub fn is_closed(&self) -> bool {
            Arc::strong_count(&self.inner) == 1
        }
    }

    impl<T> Drop for Sender<T> {
        fn drop(&mut self) {
            let i = &*self.inner;
            if i.state
                .compare_exchange(EMPTY, CANCELLED, Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                i.waker.wake();
            }
        }
    }

    impl<T> Drop for Receiver<T> {
        /// The sender (often in a callback context) may outlive this by far:
        /// the registered waker, often a whole task, goes now.
        fn drop(&mut self) {
            drop(self.inner.waker.take());
        }
    }

    impl<T> Receiver<T> {
        fn try_take(&self) -> Option<Result<T, Cancelled>> {
            let i = &*self.inner;
            match i.state.load(Ordering::Acquire) {
                FULL => {
                    i.state.store(TAKEN, Ordering::Relaxed);
                    // SAFETY: FULL observed with Acquire (initialized by
                    // `complete`); only the receiver takes, and TAKEN prevents a
                    // second read or a drop by `Inner`.
                    let value = i.value.with(|v| unsafe { v.read() });
                    // SAFETY: as above: initialized by `complete`.
                    let value = unsafe { value.assume_init() };
                    Some(Ok(value))
                }
                CANCELLED => Some(Err(Cancelled)),
                TAKEN => panic!("rt: oneshot receiver polled after completion"),
                _ => None,
            }
        }
    }

    impl<T> Future for Receiver<T> {
        type Output = Result<T, Cancelled>;

        /// # Panics
        /// If polled again after returning the value.
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            if let Some(r) = self.try_take() {
                return Poll::Ready(r);
            }
            self.inner.waker.register(cx.waker());
            self.try_take().map_or(Poll::Pending, Poll::Ready)
        }
    }

    impl<T> fmt::Debug for Sender<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Sender")
                .field("completed", &self.is_completed())
                .finish()
        }
    }

    impl<T> fmt::Debug for Receiver<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Receiver").finish_non_exhaustive()
        }
    }

    /// The sequence property shared by the exhaustive test.
    #[cfg(all(test, not(loom)))]
    pub(super) mod checks {
        use super::{Cancelled, Context, Future, Pin, Poll, Receiver, channel};
        use std::task::Waker;

        fn poll<T>(rx: &mut Receiver<T>) -> Poll<Result<T, Cancelled>> {
            Pin::new(rx).poll(&mut Context::from_waker(Waker::noop()))
        }

        /// `ops`: `true` = complete, `false` = poll; then drop the sender and
        /// poll once more.
        pub(crate) fn sequence(ops: &[bool]) {
            let (tx, mut rx) = channel::<Box<u8>>();
            let mut sent = false;
            let mut got = false;
            for &complete in ops {
                if complete {
                    let r = tx.complete(Box::new(1));
                    assert_eq!(r.is_ok(), !sent, "first complete wins");
                    sent = true;
                } else if !got {
                    match poll(&mut rx) {
                        Poll::Ready(Ok(v)) => {
                            assert!(sent && *v == 1, "value after complete");
                            got = true;
                        }
                        Poll::Ready(Err(_)) => panic!("not cancelled while the sender lives"),
                        Poll::Pending => assert!(!sent, "pending only before complete"),
                    }
                }
            }
            drop(tx);
            if !got {
                match poll(&mut rx) {
                    Poll::Ready(Ok(_)) => assert!(sent, "value iff sent"),
                    Poll::Ready(Err(Cancelled)) => assert!(!sent, "cancelled iff unsent"),
                    Poll::Pending => panic!("resolved once the sender is gone"),
                }
            }
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::oneshot::{self, Cancelled, checks};
    use std::future::Future;
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};

    #[test]
    fn oneshot_all_sequences() {
        let len = if cfg!(miri) { 4 } else { 6 };
        for mask in 0u32..(1 << len) {
            let ops: Vec<bool> = (0..len).map(|i| mask >> i & 1 == 1).collect();
            checks::sequence(&ops);
        }
    }

    #[test]
    fn oneshot_cross_thread() {
        let rounds = if cfg!(miri) { 4u32 } else { 100 };
        for i in 0..rounds {
            let (tx, rx) = oneshot::channel();
            let t = std::thread::spawn(move || {
                if i.is_multiple_of(2) {
                    tx.complete(i).unwrap();
                }
            });
            let r = crate::run(rx);
            t.join().unwrap();
            assert_eq!(
                r,
                if i.is_multiple_of(2) {
                    Ok(i)
                } else {
                    Err(Cancelled)
                },
                "round {i}"
            );
        }
    }

    #[test]
    fn dropped_receiver_releases_its_waker() {
        struct Count;
        #[expect(clippy::manual_noop_waker, reason = "its strong count is the point")]
        impl Wake for Count {
            fn wake(self: Arc<Self>) {}
        }
        let (tx, mut rx) = oneshot::channel::<u8>();
        let task = Arc::new(Count);
        let w = Waker::from(Arc::clone(&task));
        assert!(
            std::pin::Pin::new(&mut rx)
                .poll(&mut Context::from_waker(&w))
                .is_pending(),
            "pending"
        );
        drop((w, rx));
        assert_eq!(Arc::strong_count(&task), 1, "released with the receiver");
        drop(tx);
    }

    #[test]
    fn sender_sees_a_dropped_receiver() {
        let (tx, rx) = oneshot::channel::<u8>();
        assert!(!tx.is_closed(), "receiver alive");
        drop(rx);
        assert!(tx.is_closed(), "receiver gone");
        let (tx, rx) = oneshot::channel::<u8>();
        tx.complete(1).unwrap();
        assert!(!tx.is_closed(), "completed, receiver alive");
        drop(rx);
        assert!(tx.is_closed(), "completed, receiver gone");
    }

    #[test]
    fn oneshot_value_dropped_with_channel() {
        let v = Arc::new(());
        let (tx, rx) = oneshot::channel();
        tx.complete(Arc::clone(&v)).unwrap();
        drop((rx, tx));
        assert_eq!(Arc::strong_count(&v), 1, "unread value dropped");
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::oneshot::{self, Cancelled};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::task::{Context, Poll, Wake, Waker};

    struct Flag(AtomicBool);
    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, SeqCst);
        }
    }

    /// Complete (or drop) on one thread racing a poll on another: the
    /// receiver either gets the result at once or is woken for it.
    #[test]
    fn loom_oneshot_complete_races_poll() {
        for complete in [true, false] {
            loom::model(move || {
                let (tx, mut rx) = oneshot::channel::<Box<u8>>();
                let t = loom::thread::spawn(move || {
                    if complete {
                        tx.complete(Box::new(7)).unwrap();
                    }
                    drop(tx);
                });
                let flag = Arc::new(Flag(AtomicBool::new(false)));
                let w = Waker::from(Arc::clone(&flag));
                let first = Pin::new(&mut rx).poll(&mut Context::from_waker(&w));
                t.join().unwrap();
                let got = match first {
                    Poll::Ready(r) => r,
                    Poll::Pending => {
                        assert!(flag.0.load(SeqCst), "pending receiver never woken");
                        match Pin::new(&mut rx).poll(&mut Context::from_waker(&w)) {
                            Poll::Ready(r) => r,
                            Poll::Pending => panic!("woken but not ready"),
                        }
                    }
                };
                assert_eq!(
                    got.map(|b| *b),
                    if complete { Ok(7) } else { Err(Cancelled) },
                    "result"
                );
            });
        }
    }

    /// Two completions racing: exactly one wins; the value is dropped once.
    #[test]
    fn loom_oneshot_first_completer_wins() {
        loom::model(|| {
            let (tx, rx) = oneshot::channel::<Box<u8>>();
            let tx = loom::sync::Arc::new(tx);
            let tx2 = loom::sync::Arc::clone(&tx);
            let t = loom::thread::spawn(move || tx2.complete(Box::new(1)).is_ok());
            let a = tx.complete(Box::new(2)).is_ok();
            let b = t.join().unwrap();
            assert!(a ^ b, "exactly one completer wins");
            drop(rx);
        });
    }
}
