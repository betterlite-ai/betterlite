#![no_main]

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_mcp_execute::decode_responses_mcp_execute;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let limits = ApiLimits {
        max_json_bytes: 4096,
        max_event_bytes: 4096,
        max_items: 64,
    };
    let _result = decode_responses_mcp_execute(bytes, &limits);
});
