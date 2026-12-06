#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| vidlib_fuzz::xmp_sidecar(data));
