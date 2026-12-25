#![no_main]

use betterlite_server::app::edge::ui::ranges::normalize;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    if let Ok(Some(value)) = normalize(input, 4) {
        assert!(value.as_bytes().starts_with(b"bytes="));
    }
});
