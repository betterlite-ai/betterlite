#![no_main]
use betterlite_server_management::login_routes::decode_login_request;
use libfuzzer_sys::fuzz_target;
fuzz_target!(|bytes: &[u8]| {
    let _decoded = decode_login_request(bytes);
});
