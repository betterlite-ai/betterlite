use betterlite_http::proxy::limits::body_text::body_text;
use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use bytes::Bytes;
use http::{HeaderMap, Method};
use url::Url;

pub use betterlite_http::proxy::limits::body_text::{
    HeaderEncoding, decode_value, header_encoding,
};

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
        ExchangeBody::Bytes(bytes) => UpstreamBodyText::Read(body_text(headers, bytes)),
    }
}
