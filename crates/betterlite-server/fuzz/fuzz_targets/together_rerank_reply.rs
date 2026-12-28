#![no_main]

use betterlite_openai::together_ai_rerank::transform_response;
use libfuzzer_sys::fuzz_target;
use uuid::Uuid;

fuzz_target!(|bytes: &[u8]| {
    if let Ok(value) = serde_json::from_slice(bytes) {
        let _reply = transform_response(&value, &Uuid::nil);
    }
});
