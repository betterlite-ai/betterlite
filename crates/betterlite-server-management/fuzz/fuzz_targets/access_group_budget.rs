#![no_main]

use betterlite_server_management::model_group_budget::request::decode_access_group_budget;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _decoded = decode_access_group_budget(bytes);
});
