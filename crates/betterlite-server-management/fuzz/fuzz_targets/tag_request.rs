#![no_main]

use betterlite_server_management::tag_writes::decode::decode_tag_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _decoded = decode_tag_request(bytes);
});
