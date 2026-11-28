#![no_main]

use axum::body::Bytes;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue};
use betterlite_server::pass_through_logging::success_completion::exchange::{
    ExchangeBody, decode_response_text,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let split = data.iter().position(|byte| *byte == b'\n');
    let (content_type, body) = match split {
        Some(index) => (&data[..index], &data[index + 1..]),
        None => (data, &[][..]),
    };
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_bytes(content_type) {
        headers.insert(CONTENT_TYPE, value);
    }
    drop(decode_response_text(
        &headers,
        &ExchangeBody::Bytes(Bytes::copy_from_slice(body)),
    ));
});
