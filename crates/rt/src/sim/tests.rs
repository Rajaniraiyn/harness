//! Internals of the simulator.

use super::{Event, SplitMix, Trace};
use crate::clock::Instant;

#[test]
fn below_is_in_range_and_covers() {
    let mut r = SplitMix(7);
    let mut seen = [false; 5];
    for _ in 0..1000 {
        let x = r.below(5);
        assert!(x < 5, "in range");
        seen[x as usize] = true;
    }
    assert!(seen.iter().all(|&s| s), "every value drawn");
    assert_eq!(SplitMix(1).next(), SplitMix(1).next(), "seeded");
}

#[test]
fn trace_hash_depends_on_every_field() {
    let h = |task, ev: Event| {
        let mut t = Trace::default();
        t.push(false, Instant::from_nanos(5), task, ev);
        t.hash()
    };
    assert_ne!(h(1, Event::Poll), h(2, Event::Poll), "task");
    assert_ne!(h(1, Event::Poll), h(1, Event::Done), "event");
    assert_ne!(
        h(1, Event::Note("a".into())),
        h(1, Event::Note("b".into())),
        "note"
    );
    let mut t = Trace::default();
    t.push(true, Instant::from_nanos(1), 0, Event::Poll);
    assert_eq!(t.events().len(), 1, "recorded");
    assert_eq!(t.steps(), 1, "counted");
}
