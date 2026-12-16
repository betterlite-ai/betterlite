#![no_main]

use axum::http::{HeaderMap, HeaderValue, header};
use betterlite_server::auth::auth_route_patterns::key_auth::is_form_content_type;
use betterlite_server::auth::auth_route_patterns::key_auth::websocket_body::websocket_synthetic_body;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|content_type: &[u8]| {
    let _is_form = is_form_content_type(content_type);
    if let Ok(value) = HeaderValue::from_bytes(content_type) {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, value);
        drop(websocket_synthetic_body(&headers, Some("gpt-model")));
    }
});
