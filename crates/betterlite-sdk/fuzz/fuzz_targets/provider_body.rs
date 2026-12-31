#![no_main]

use betterlite_sdk::completion_call::error::{provider_body, sent_body};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let sent = sent_body(bytes);
    let _body = sent.as_ref().and_then(provider_body);
});
