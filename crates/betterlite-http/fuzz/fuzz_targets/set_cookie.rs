#![no_main]

use std::str;

use betterlite_http::proxy::outbound::parse_redirect_cookie;
use libfuzzer_sys::fuzz_target;
use time::OffsetDateTime;
use url::Url;

fuzz_target!(|bytes: &[u8]| {
    let Ok(text) = str::from_utf8(bytes.get(..0x4000).unwrap_or(bytes)) else {
        return;
    };
    if let Ok(url) = Url::parse("http://api.example.org:8000/v1/a%2fb/start") {
        let _cookie = parse_redirect_cookie(text, &url, OffsetDateTime::UNIX_EPOCH);
    }
});
