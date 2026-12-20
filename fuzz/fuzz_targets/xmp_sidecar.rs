#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| tapelib_fuzz::xmp_sidecar(data));
