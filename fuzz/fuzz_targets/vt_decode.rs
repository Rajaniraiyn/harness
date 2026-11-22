//! Terminal input decoding: any bytes, in any read sizes, with stalled keys
//! timing out.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| input::fuzz::decode(data));
