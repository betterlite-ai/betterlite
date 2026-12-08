#![no_main]

use betterlite_server_mcp::mcp::oauth_browser::reply::cookies::parse_cookie_header;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(parse_cookie_header(bytes));
});
