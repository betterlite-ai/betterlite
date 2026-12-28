#![no_main]

use betterlite_server::auth::auth_route_patterns::key_auth::websocket_key_from_sources;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(websocket_key_from_sources(Some(bytes), None, None));
    drop(websocket_key_from_sources(None, Some(bytes), None));
    drop(websocket_key_from_sources(None, None, Some(bytes)));
    drop(websocket_key_from_sources(
        Some(b""),
        Some(bytes),
        Some(bytes),
    ));
    drop(websocket_key_from_sources(
        Some(b""),
        Some(b""),
        Some(bytes),
    ));
});
