//! The git index reader, and searches over whatever listing it accepts.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| find::fuzz::index(data));
