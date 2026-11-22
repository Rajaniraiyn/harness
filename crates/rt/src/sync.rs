//! Executor-agnostic synchronization primitives.

pub mod oneshot {
    //! Single-value channel whose sender completes through `&self`.
    //!
    //! Built for FFI callbacks: put the [`Sender`] in the callback context and
    //! call [`Sender::complete`] from whichever callback finishes first — no
    //! `Mutex<Option<Sender>>`. Dropping the sender uncompleted resolves the
    //! [`Receiver`] with [`Cancelled`].

    use std::cell::UnsafeCell;
    use std::fmt;
    use std::future::Future;
    use std::mem::MaybeUninit;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::task::{Context, Poll};

    use atomic_waker::AtomicWaker;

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
            if *self.state.get_mut() == FULL {
                // SAFETY: FULL means initialized and not yet taken.
                unsafe { self.value.get_mut().assume_init_drop() };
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
            unsafe { (*i.value.get()).write(value) };
            i.state.store(FULL, Ordering::Release);
            i.waker.wake();
            Ok(())
        }

        /// `true` once a [`complete`](Self::complete) call won (its value
        /// may still be on its way to the receiver).
        pub fn is_completed(&self) -> bool {
            self.inner.state.load(Ordering::Acquire) != EMPTY
        }

        /// `true` once the [`Receiver`] was dropped: nobody waits for a value
        /// any more (one sent now would only be dropped with the channel), so
        /// the work that would produce it can be skipped. Lock-free and free
        /// for everyone else: neither half is `Clone`, so the channel's own
        /// count falls to this sender's alone exactly when the receiver went.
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
                    let slot = i.value.get();
                    // SAFETY: FULL observed with Acquire; only the receiver
                    // takes, and TAKEN prevents a second read / drop.
                    let value = unsafe { slot.read() };
                    // SAFETY: as above; initialized by `complete`.
                    Some(Ok(unsafe { value.assume_init() }))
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

    #[cfg(any(test, kani))]
    pub(super) mod checks {
        use super::*;
        use std::task::Waker;

        fn poll<T>(rx: &mut Receiver<T>) -> Poll<Result<T, Cancelled>> {
            Pin::new(rx).poll(&mut Context::from_waker(Waker::noop()))
        }

        /// `ops`: `true` = complete, `false` = poll; then drop the sender and poll once more.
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
                        Poll::Ready(Err(_)) => panic!("not cancelled while sender lives"),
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

#[cfg(test)]
mod tests {
    use super::oneshot::{self, Cancelled, checks};

    #[test]
    #[cfg_attr(miri, ignore = "exhaustive model: minutes under Miri")]
    fn oneshot_all_sequences() {
        for mask in 0u32..(1 << 6) {
            let ops: Vec<bool> = (0..6).map(|i| mask >> i & 1 == 1).collect();
            checks::sequence(&ops);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "spawns a thread per iteration; slow under MIRI")]
    fn oneshot_cross_thread() {
        for i in 0..100u32 {
            let (tx, rx) = oneshot::channel();
            let t = std::thread::spawn(move || {
                if i % 2 == 0 {
                    tx.complete(i).expect("first");
                }
            });
            let r = crate::run(rx);
            t.join().expect("sender thread");
            assert_eq!(
                r,
                if i % 2 == 0 { Ok(i) } else { Err(Cancelled) },
                "round {i}"
            );
        }
    }

    /// A pending receiver dropped before the sender releases its waker.
    #[test]
    fn dropped_receiver_releases_its_waker() {
        use std::future::Future;
        use std::sync::Arc;
        use std::task::{Context, Wake, Waker};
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
                .is_pending()
        );
        drop((w, rx));
        assert_eq!(Arc::strong_count(&task), 1, "released with the receiver");
        drop(tx);
    }

    /// The sender sees the receiver go, whether or not it was polled or
    /// completed; a live receiver keeps it open.
    #[test]
    fn sender_sees_a_dropped_receiver() {
        let (tx, rx) = oneshot::channel::<u8>();
        assert!(!tx.is_closed(), "receiver alive");
        drop(rx);
        assert!(tx.is_closed(), "receiver gone");
        let (tx, rx) = oneshot::channel::<u8>();
        tx.complete(1).expect("first");
        assert!(!tx.is_closed(), "completed, receiver alive");
        drop(rx);
        assert!(tx.is_closed(), "completed, receiver gone");
        let (tx, rx) = oneshot::channel::<u8>();
        let t = std::thread::spawn(move || drop(rx));
        t.join().expect("receiver thread");
        assert!(tx.is_closed(), "dropped on another thread");
    }

    #[test]
    fn oneshot_value_dropped_with_channel() {
        let v = std::sync::Arc::new(());
        let (tx, rx) = oneshot::channel();
        tx.complete(std::sync::Arc::clone(&v)).expect("first");
        drop((rx, tx));
        assert_eq!(std::sync::Arc::strong_count(&v), 1, "unread value dropped");
    }

    #[test]
    fn oneshot_miri_cross_thread() {
        let (tx, rx) = oneshot::channel::<String>();
        let t = std::thread::spawn(move || tx.complete("hi".into()).expect("first"));
        assert_eq!(crate::run(rx).as_deref(), Ok("hi"));
        t.join().expect("sender thread");
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    #[kani::unwind(5)]
    fn oneshot_any_sequence() {
        let ops: [bool; 4] = kani::any();
        super::oneshot::checks::sequence(&ops);
    }
}
