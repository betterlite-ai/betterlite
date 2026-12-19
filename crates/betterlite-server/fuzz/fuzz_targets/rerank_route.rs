#![no_main]

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_server::api::rerank_routes::decode::decode_rerank_route;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    drop(decode_rerank_route(body, ApiLimits::default()));
    // one below the body length so every non-empty input crosses the size refusal
    let tight = ApiLimits {
        max_json_bytes: body.len().saturating_sub(1),
        ..ApiLimits::default()
    };
    drop(decode_rerank_route(body, tight));
});
