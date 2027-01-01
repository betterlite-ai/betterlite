#![no_main]

use betterlite_oracle::case::Request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    if let Some(fields) = Request::decode_form_fields(bytes) {
        assert!(fields.is_sorted_by(|left, right| left.0 <= right.0));
    }
});
