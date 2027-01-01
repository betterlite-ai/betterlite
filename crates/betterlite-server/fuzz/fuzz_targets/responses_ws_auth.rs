#![no_main]

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_server::api::responses_ws_auth::decode_responses_ws_auth;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let limits = ApiLimits {
        max_json_bytes: 64,
        max_event_bytes: 64,
        max_items: 4,
    };
    let _frame = decode_responses_ws_auth(bytes, &limits);
});
