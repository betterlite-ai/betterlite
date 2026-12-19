#![no_main]

use betterlite_server_ops::policy_compliance_routes::request::decode_test_request;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_test_request(bytes));
});
