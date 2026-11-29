#![no_main]

use axum::body::Bytes;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue};
use betterlite_server_passthrough::pass_through_logging::success_completion::exchange::{
    ExchangeBody, decode_response_text,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut chunks = data.split(|byte| *byte == b'\n');
    let content_type = chunks.next().unwrap_or_default();
    let body = chunks.next().unwrap_or_default();
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_bytes(content_type) {
        headers.insert(CONTENT_TYPE, value);
    }
    drop(decode_response_text(
        &headers,
        &ExchangeBody::Bytes(Bytes::copy_from_slice(body)),
    ));
});
