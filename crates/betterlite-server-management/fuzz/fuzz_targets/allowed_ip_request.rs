#![no_main]

use betterlite_server_management::allowed_ip_routes::request::decode_allowed_ip_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    drop(decode_allowed_ip_request(None, data));
});
