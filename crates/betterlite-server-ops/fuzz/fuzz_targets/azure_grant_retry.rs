#![no_main]

use std::time::Duration;

use betterlite_azure::azure_username_password::transport::retry_delay;
use betterlite_server_ops::redis_cloud_auth::azure_http::retry_date;
use http::{HeaderMap, HeaderValue};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    if let Ok(value) = HeaderValue::from_bytes(bytes) {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", value);
        let _delay = retry_delay(429, &headers, Duration::ZERO, Duration::ZERO, retry_date);
    }
});
