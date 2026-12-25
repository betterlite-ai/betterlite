#![no_main]

use betterlite_server_ops::tool_policy_routes::decode::{
    decode_override_query, decode_tool_policy,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_tool_policy(bytes));
    drop(decode_override_query(bytes));
});
