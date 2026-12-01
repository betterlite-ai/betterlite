#![no_main]

use betterlite_server::policy_crud_routes::request::{
    decode_attachment_create, decode_policy_create, decode_policy_update,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _policy_create = decode_policy_create(bytes);
    let _policy_update = decode_policy_update(bytes);
    let _attachment_create = decode_attachment_create(bytes);
});
