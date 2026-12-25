#![no_main]

use betterlite_server_ops::policy_template_routes::request::decode_enrich_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_enrich_request(bytes, 100));
});
