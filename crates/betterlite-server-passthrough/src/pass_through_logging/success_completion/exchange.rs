use std::str;

use betterlite_http::proxy::limits::body_text::body_text;
use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use bytes::Bytes;
use http::{HeaderMap, Method};
use url::Url;

// LiteLLM's httpx.Response as the success handler sees it, with the upstream request it answered.
pub struct UpstreamExchange {
    pub status_code: u16,
    pub response_headers: HeaderMap,
    pub request_method: Method,
    pub request_url: Url,
    pub request_headers: HeaderMap,
    pub body: ExchangeBody,
}

// Bytes is a buffered HTTP body, Text the WebSocket stand-in's fixed text, NotRead a relayed body.
pub enum ExchangeBody {
    Bytes(Bytes),
    Text(String),
    NotRead,
}

#[must_use]
pub fn decode_response_text(headers: &HeaderMap, body: &ExchangeBody) -> UpstreamBodyText {
    match body {
        ExchangeBody::NotRead => UpstreamBodyText::NotRead,
        ExchangeBody::Text(text) => UpstreamBodyText::Read(text.clone()),
        ExchangeBody::Bytes(bytes) => {
            body_text(headers, bytes).map_or(UpstreamBodyText::NotRead, UpstreamBodyText::Read)
        }
    }
}

// httpx decodes every header with one encoding for the whole map: ascii, then utf-8, then iso-8859-1
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderEncoding {
    Ascii,
    Utf8,
    Latin1,
}

#[must_use]
pub fn header_encoding(headers: &HeaderMap) -> HeaderEncoding {
    let mut ascii = true;
    let mut utf8 = true;
    for (_name, value) in headers {
        let bytes = value.as_bytes();
        ascii &= bytes.is_ascii();
        utf8 &= str::from_utf8(bytes).is_ok();
    }
    if ascii {
        HeaderEncoding::Ascii
    } else if utf8 {
        HeaderEncoding::Utf8
    } else {
        HeaderEncoding::Latin1
    }
}

#[must_use]
pub fn decode_value(value: &[u8], encoding: HeaderEncoding) -> String {
    match (encoding, str::from_utf8(value)) {
        (HeaderEncoding::Ascii | HeaderEncoding::Utf8, Ok(text)) => text.to_owned(),
        // ISO-8859-1 maps every byte to the code point with the same value
        (HeaderEncoding::Latin1, _) | (HeaderEncoding::Ascii | HeaderEncoding::Utf8, Err(_)) => {
            value.iter().map(|byte| char::from(*byte)).collect()
        }
    }
}
