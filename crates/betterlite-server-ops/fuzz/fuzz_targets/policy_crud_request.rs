#![no_main]

use betterlite_server_ops::policy_crud_routes::request::{
    decode_attachment_create, decode_policy_create, decode_policy_update,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_policy_create(bytes));
    drop(decode_policy_update(bytes));
    drop(decode_attachment_create(bytes));
});
