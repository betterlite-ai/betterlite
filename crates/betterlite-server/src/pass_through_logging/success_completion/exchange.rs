use std::mem;
use std::str;

use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use bytes::Bytes;
use encoding_rs::{Encoding, UTF_8};
use http::header::CONTENT_TYPE;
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
        ExchangeBody::Bytes(bytes) => UpstreamBodyText::Read(decode_bytes(headers, bytes)),
    }
}

// httpx Response.text: the Content-Type charset when it names a known codec, else utf-8, errors="replace".
fn decode_bytes(headers: &HeaderMap, bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let label = charset_label(headers);
    let encoding = label
        .as_deref()
        .and_then(|name| Encoding::for_label(name.as_bytes()))
        .unwrap_or(UTF_8);
    // Python's "utf-16" codec reads the byte-order mark; its explicit-endian siblings keep it as U+FEFF
    if label.as_deref() == Some("utf-16") {
        return encoding.decode(bytes).0.into_owned();
    }
    encoding.decode_without_bom_handling(bytes).0.into_owned()
}

// httpx joins repeated headers with ", " before parsing the parameter list.
fn charset_label(headers: &HeaderMap) -> Option<String> {
    let encoding = header_encoding(headers);
    let mut values = headers.get_all(CONTENT_TYPE).iter();
    let first = decode_value(values.next()?.as_bytes(), encoding);
    let mut joined = first;
    for value in values {
        joined.push_str(", ");
        joined.push_str(&decode_value(value.as_bytes(), encoding));
    }
    charsets(&joined).into_iter().next()
}

// httpx decodes every header with one encoding for the whole map: ascii, then utf-8, then iso-8859-1
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HeaderEncoding {
    Ascii,
    Utf8,
    Latin1,
}

pub(super) fn header_encoding(headers: &HeaderMap) -> HeaderEncoding {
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

pub(super) fn decode_value(value: &[u8], encoding: HeaderEncoding) -> String {
    match (encoding, str::from_utf8(value)) {
        (HeaderEncoding::Ascii | HeaderEncoding::Utf8, Ok(text)) => text.to_owned(),
        // ISO-8859-1 maps every byte to the code point with the same value
        _ => value.iter().map(|byte| char::from(*byte)).collect(),
    }
}

// The charset parameters of one Content-Type value, in order; email's get_param takes the first.
fn charsets(content_type: &str) -> Vec<String> {
    let mut parameters = Vec::new();
    for parameter in split_parameters(content_type).into_iter().skip(1) {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("charset") {
            parameters.push(unquote(value.trim()).to_ascii_lowercase());
        }
    }
    parameters
}

// Split on semicolons that are not inside a quoted parameter value.
fn split_parameters(content_type: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for character in content_type.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' if quoted => {
                current.push(character);
                escaped = true;
            }
            '"' => {
                current.push(character);
                quoted = !quoted;
            }
            ';' if !quoted => parts.push(mem::take(&mut current)),
            other => current.push(other),
        }
    }
    parts.push(current);
    parts
}

fn unquote(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(value)
}
