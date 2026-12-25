#![no_main]

use betterlite_guardrails::prompt_security_conversation::wire::Reply;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _reply = serde_json::from_slice::<Reply>(bytes);
});
