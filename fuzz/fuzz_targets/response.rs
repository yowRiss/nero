#![no_main]

libfuzzer_sys::fuzz_target!(|input: &[u8]| nero::fuzzing::response(input));
