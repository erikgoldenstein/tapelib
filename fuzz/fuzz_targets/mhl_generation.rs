#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| vidlib_fuzz::mhl_generation(data));
