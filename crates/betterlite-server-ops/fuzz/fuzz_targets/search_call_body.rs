#![no_main]

use betterlite_server_ops::search_call_routes::decode::{decode_body, query_tool_name};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|body: &[u8]| {
    drop(decode_body(body));
    drop(query_tool_name(body));
});
