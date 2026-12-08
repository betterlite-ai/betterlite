#![no_main]

use betterlite_server_ops::policy_inspect_routes::request::{
    decode_match_context, decode_resolve_request, decode_validate_request,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_validate_request(bytes));
    drop(decode_resolve_request(bytes));
    drop(decode_match_context(bytes));
});
