#![no_main]

use betterlite_harness::serve::body::parse_request_body;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    if let Ok(object) = parse_request_body(bytes) {
        let encoded = serde_json::to_vec(&object).unwrap_or_default();
        assert!(encoded.starts_with(b"{"));
    }
});
