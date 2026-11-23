//! Linux / Android: two embedder threads dispatching one set while registrations retire
//! inside callbacks. A batch's retired entries must wait for that batch: one thread's pass
//! never frees what another thread's running batch still has events for.

#![cfg(any(target_os = "linux", target_os = "android"))]

use std::{
    num::NonZeroU32,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[test]
fn concurrent_dispatch_never_frees_a_running_batchs_entries() {
    const ROUNDS: u32 = 400;
    let driver = rt::epoll::claim().expect("the first claim drives the set");
    let budget = NonZeroU32::new(8).expect("nonzero");
    let stop = Arc::new(AtomicBool::new(false));
    let dispatchers: Vec<_> = (0..2)
        .map(|_| {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    driver.dispatch(budget);
                }
            })
        })
        .collect();

    let ran = Arc::new(AtomicU32::new(0));
    for _ in 0..ROUNDS {
        // Each timer drops itself (a retire inside a batch) and a neighbour with it.
        let slots: Arc<[Mutex<Option<rt::Timer>>; 3]> = Arc::new(Default::default());
        for index in 0..3 {
            let (slots_in, counted) = (Arc::clone(&slots), Arc::clone(&ran));
            let timer = rt::Timer::new(rt::Qos::Interactive, move || {
                counted.fetch_add(1, Ordering::SeqCst);
                for neighbour in [index, (index + 1) % 3] {
                    drop(slots_in[neighbour].lock().expect("slot").take());
                }
            })
            .expect("timer");
            // Stored before it can fire, so its callback always finds it.
            slots[index]
                .lock()
                .expect("slot")
                .insert(timer)
                .set(Instant::now());
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while slots
            .iter()
            .any(|slot| slot.lock().expect("slot").is_some())
        {
            assert!(Instant::now() < deadline, "a callback never ran");
            thread::yield_now();
        }
    }
    stop.store(true, Ordering::Release);
    for dispatcher in dispatchers {
        dispatcher.join().expect("dispatcher");
    }
    assert!(ran.load(Ordering::SeqCst) >= ROUNDS, "callbacks ran");
}
