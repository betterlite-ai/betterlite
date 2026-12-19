#![no_main]

use std::str;

use betterlite_provider::self_hosted_dispatch::native::oobabooga::decode_stream_line;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    if let Ok(line) = str::from_utf8(bytes) {
        let _decoded = decode_stream_line(line);
    }
});
