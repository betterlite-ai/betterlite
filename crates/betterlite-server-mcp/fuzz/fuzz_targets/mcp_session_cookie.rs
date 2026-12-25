#![no_main]

use std::str::from_utf8;

use betterlite_server_mcp::mcp::oauth_routes::cookie_auth::decode_session_cookie;
use chrono::{DateTime, Utc};
use libfuzzer_sys::fuzz_target;
use secrecy::SecretString;

fuzz_target!(|bytes: &[u8]| {
    let Ok(token) = from_utf8(bytes) else {
        return;
    };
    let Some(now) = DateTime::<Utc>::from_timestamp(1_777_896_000, 0) else {
        return;
    };
    let master_key = SecretString::from("sk-fuzz-master-key");
    let _decoded = decode_session_cookie(token, &master_key, now);
});
