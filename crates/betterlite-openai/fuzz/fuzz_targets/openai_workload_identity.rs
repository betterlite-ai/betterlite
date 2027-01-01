#![no_main]

use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::workload_identity::exchange::token_from_response;
use http::HeaderMap;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let mut response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: bytes.to_vec(),
    };
    for status in [200, 400, 401, 403] {
        response.status = status;
        let _decoded = token_from_response(&response);
    }
});
