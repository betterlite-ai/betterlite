#![no_main]

use std::time::Duration;

use betterlite_azure::azure_username_password::transport::{GrantReply, retry_delay};
use http::{HeaderMap, HeaderValue};
use libfuzzer_sys::fuzz_target;
use secrecy::SecretSlice;

fuzz_target!(|bytes: &[u8]| {
    let mut reply = GrantReply {
        status: 403,
        content_type: None,
        body: SecretSlice::from(bytes.to_vec()),
    };
    let _token = reply.decode("client", 0);
    if let Ok(value) = HeaderValue::from_bytes(bytes) {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", value);
        let _delay = retry_delay(429, &headers, 0, Duration::ZERO);
    }
    if let Ok(header) = str::from_utf8(bytes) {
        reply.content_type = Some(header.to_owned());
        reply.body = SecretSlice::from(br#"{"error":"invalid_grant"}"#.to_vec());
        let _response = reply.decode("client", 0);
    }
});
