#![no_main]

use std::str::from_utf8;

use betterlite_server_mcp::mcp_toolsets_and_sessions::models::decode_selectors;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let Ok(raw) = from_utf8(bytes) else {
        return;
    };
    let _selectors = decode_selectors(raw);
});
