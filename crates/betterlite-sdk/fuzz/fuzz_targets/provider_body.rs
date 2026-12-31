#![no_main]

use betterlite_sdk::completion_call::error::provider_body;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _body = provider_body(bytes);
});
