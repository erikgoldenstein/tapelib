#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| vidlib_fuzz::edit_formats(data));
