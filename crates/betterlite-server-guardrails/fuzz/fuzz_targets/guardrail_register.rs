#![no_main]

use betterlite_server_guardrails::guardrails::submissions::models::decode_register_body;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    drop(decode_register_body(body));
});
