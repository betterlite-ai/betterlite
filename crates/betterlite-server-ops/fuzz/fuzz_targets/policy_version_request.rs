#![no_main]

use betterlite_server_ops::policy_version_routes::request::{
    decode_version_create, decode_version_status,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    drop(decode_version_create(body));
    drop(decode_version_status(body));
});
