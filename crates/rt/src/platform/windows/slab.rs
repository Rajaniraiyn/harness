//! Completion keys for a port several threads drain: a slab of slots, each
//! holding a value and a generation, addressed by a token (`index |
//! generation << 32`) that goes to the OS as the completion key.
//!
//! Why: one thread may have dequeued a notification for a registration and
//! not yet looked at it while another dequeues that registration's final
//! `REMOVE`. A raw pointer as the key would then be freed under the first.
//! With tokens the first finds the generation moved on and skips the stale
//! event (its registration is gone); a slot whose value it did clone stays
//! alive in that clone. Slots never move or free: memory is the high-water
//! mark of live registrations, in chunks that double (64, 128, … slots), so
//! a process with a few sockets holds one 64-slot chunk. A slot whose
//! generation would wrap is retired, never reused, so a token cannot come back to life however long a stale
//! one waits.

use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// Slots in the first chunk; chunk `k` has `FIRST << k`.
const FIRST: usize = 64;
/// Chunks: up to `FIRST * (2^DIR - 1)` (~2M) live registrations.
const DIR: usize = 15;
/// Slots in all chunks.
const SLOTS: usize = FIRST * ((1 << DIR) - 1);

/// The chunk holding slot `index`, and the slot's offset in it.
const fn locate(index: usize) -> (usize, usize) {
    let k = (index / FIRST + 1).ilog2() as usize;
    (k, index - FIRST * ((1 << k) - 1))
}

/// A token's two halves.
const fn split(token: u64) -> (usize, u32) {
    ((token & 0xffff_ffff) as usize, (token >> 32) as u32)
}

const fn join(index: usize, generation: u32) -> u64 {
    index as u64 | (generation as u64) << 32
}

#[derive(Debug)]
struct Slot<T> {
    /// The live value's generation, or the next one while empty. Starts at
    /// 1, so no token is 0 (the null completion key).
    generation: u32,
    value: Option<T>,
}

type Chunk<T> = OnceLock<Box<[Mutex<Slot<T>>]>>;

/// Indexed by [`join`]ed tokens; see the module docs.
#[derive(Debug)]
pub(super) struct Slab<T> {
    chunks: [Chunk<T>; DIR],
    /// Empty, reusable slots, and the next never-used index.
    free: Mutex<(Vec<u32>, usize)>,
}

impl<T: Clone> Slab<T> {
    pub(super) const fn new() -> Self {
        Self {
            chunks: [const { OnceLock::new() }; DIR],
            free: Mutex::new((Vec::new(), 0)),
        }
    }

    fn slot(&self, index: usize) -> Option<MutexGuard<'_, Slot<T>>> {
        let (k, offset) = locate(index);
        let slot = self.chunks.get(k)?.get()?.get(offset)?;
        Some(slot.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Store `value`; its token, or `None` with every slot in use.
    pub(super) fn insert(&self, value: T) -> Option<u64> {
        let index = {
            let mut free = self.free.lock().unwrap_or_else(PoisonError::into_inner);
            match free.0.pop() {
                Some(i) => i as usize,
                None if free.1 < SLOTS => {
                    free.1 += 1;
                    free.1 - 1
                }
                None => return None,
            }
        };
        let k = locate(index).0;
        self.chunks[k].get_or_init(|| {
            (0..FIRST << k)
                .map(|_| {
                    Mutex::new(Slot {
                        generation: 1,
                        value: None,
                    })
                })
                .collect()
        });
        let mut slot = self.slot(index)?;
        slot.value = Some(value);
        Some(join(index, slot.generation))
    }

    /// A clone of `token`'s value, if it is still the live one.
    pub(super) fn get(&self, token: u64) -> Option<T> {
        let (index, generation) = split(token);
        let slot = self.slot(index)?;
        (slot.generation == generation)
            .then(|| slot.value.clone())
            .flatten()
    }

    /// Take `token`'s value out and free its slot (unless its generation is
    /// spent); `None` if `token` is stale.
    pub(super) fn remove(&self, token: u64) -> Option<T> {
        let (index, generation) = split(token);
        let value = {
            let mut slot = self.slot(index)?;
            if slot.generation != generation {
                return None;
            }
            let value = slot.value.take()?;
            match slot.generation.checked_add(1) {
                Some(next) => slot.generation = next,
                // Retired: never handed out again.
                None => return Some(value),
            }
            value
        };
        self.free
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .push(index as u32);
        Some(value)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn chunks_tile_the_index_space() {
        let mut expect = (0, 0);
        for index in 0..FIRST * 7 + 5 {
            assert_eq!(locate(index), expect, "index {index}");
            expect.1 += 1;
            if expect.1 == FIRST << expect.0 {
                expect = (expect.0 + 1, 0);
            }
        }
        assert_eq!(
            locate(SLOTS - 1),
            (DIR - 1, (FIRST << (DIR - 1)) - 1),
            "last"
        );
    }

    #[test]
    fn stale_tokens_never_reach_a_reused_slot() {
        let slab = Slab::<u32>::new();
        let a = slab.insert(1).expect("room");
        assert_ne!(a, 0, "never the null key");
        assert_eq!(slab.get(a), Some(1), "live");
        assert_eq!(slab.remove(a), Some(1), "removed");
        assert_eq!(slab.get(a), None, "stale after remove");
        assert_eq!(slab.remove(a), None, "removed once");
        let b = slab.insert(2).expect("room");
        assert_eq!(split(b).0, split(a).0, "slot reused");
        assert_eq!(slab.get(a), None, "the old token stays stale");
        assert_eq!(slab.get(b), Some(2), "the new one is live");
    }

    #[test]
    fn a_spent_generation_retires_its_slot() {
        let slab = Slab::<u32>::new();
        let a = slab.insert(1).expect("room");
        slab.slot(split(a).0).expect("slot").generation = u32::MAX;
        let last = join(split(a).0, u32::MAX);
        assert_eq!(slab.remove(last), Some(1), "removed");
        let b = slab.insert(2).expect("room");
        assert_ne!(split(b).0, split(a).0, "retired slot not reused");
        assert_eq!(slab.get(last), None, "and its last token is dead");
    }

    /// Model of two drainers: tokens are removed while other threads look
    /// them up; a lookup sees either the live value of that very token or
    /// nothing, never another registration's.
    #[test]
    fn lookups_racing_removes_see_their_own_value_or_none() {
        use std::sync::Arc;
        let slab = Arc::new(Slab::<u64>::new());
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let slab = Arc::clone(&slab);
                std::thread::spawn(move || {
                    for i in 0..20_000u64 {
                        let value = t << 32 | i;
                        let token = slab.insert(value).expect("room");
                        assert_eq!(slab.get(token), Some(value), "own value");
                        assert_eq!(slab.remove(token), Some(value), "removed");
                        assert_eq!(slab.get(token), None, "gone");
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("thread");
        }
        assert!(slab.free.lock().unwrap().1 <= 4, "slots reused, not grown");
    }
}
