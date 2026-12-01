#![no_main]

use betterlite_auth::auth_headers::decode::decode_auth_headers;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_auth_headers(bytes));
});
