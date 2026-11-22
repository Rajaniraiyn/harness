//! Standalone cargo-fuzz target for the finder. Build this file as a fuzz binary.
#![no_main]

#[path = "mod.rs"]
mod find;

use std::{hint::black_box, num::NonZeroUsize};

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if let Ok(files) = find::Files::parse(data) {
        let mut scratch = find::Scratch::default();
        let limit = NonZeroUsize::new(8).unwrap_or(NonZeroUsize::MIN);
        for query in ["", "a", "src/", "é", "ab/c"] {
            for hit in files.search(query, limit, &mut scratch) {
                black_box(hit);
            }
        }
    }
});
