#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../../src/routes/completions/stepped/header_order.rs"]
mod header_order;

fuzz_target!(|body: &[u8]| {
    let fields = serde_json::from_slice(body).unwrap_or_default();
    drop(header_order::encode_fields(body, fields));
});
