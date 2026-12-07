#![no_main]

use betterlite_server_management::jwt_mapping_api::decode::decode_jwt_mapping_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _decoded = decode_jwt_mapping_request(bytes);
});
