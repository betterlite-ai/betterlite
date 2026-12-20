#![no_main]

use betterlite_server_ops::prompt_cache_routes::requests::query::decode_requests_query;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _result = decode_requests_query(bytes);
});
