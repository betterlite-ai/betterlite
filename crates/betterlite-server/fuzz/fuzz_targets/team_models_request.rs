#![no_main]

use betterlite_server_management::team_models::decode::decode_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_request(bytes));
});
