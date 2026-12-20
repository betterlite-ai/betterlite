#![no_main]

use betterlite_server_ops::policy_catalog_routes::decode_suggest_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _outcome = decode_suggest_request(bytes);
});
