#![no_main]

use betterlite_server_guardrails::pipeline_test_route::request::decode_pipeline_test_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    drop(decode_pipeline_test_request(body));
});
