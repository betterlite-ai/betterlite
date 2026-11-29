use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use bytes::Bytes;
use encoding_rs::{Encoding, UTF_8};
use http::header::CONTENT_TYPE;
use http::{HeaderMap, HeaderValue, Method};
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
        .and_then(|label| Encoding::for_label(label.as_bytes()))
        .unwrap_or(UTF_8);
    // Python's "utf-16" codec reads the byte-order mark; its explicit-endian siblings keep it as U+FEFF
    if label.as_deref() == Some("utf-16") {
        return encoding.decode(bytes).0.into_owned();
    }
    encoding.decode_without_bom_handling(bytes).0.into_owned()
}

// httpx joins repeated headers with ", " before parsing the parameter list.
fn charset_label(headers: &HeaderMap) -> Option<String> {
    let mut values = headers.get_all(CONTENT_TYPE).iter();
    let first = header_text(values.next()?);
    let mut joined = first;
    for value in values {
        joined.push_str(", ");
        joined.push_str(&header_text(value));
    }
    charsets(&joined).into_iter().next().flatten()
}

// A header that is not visible ASCII carries no charset name, so it reads as empty.
fn header_text(value: &HeaderValue) -> String {
    match value.to_str() {
        Ok(text) => text.to_owned(),
        Err(_error) => String::new(),
    }
}

// The charset parameters of one Content-Type value, in order; email's get_param takes the first.
fn charsets(content_type: &str) -> Vec<Option<String>> {
    let mut parameters = Vec::new();
    for parameter in split_parameters(content_type).into_iter().skip(1) {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("charset") {
            parameters.push(Some(unquote(value.trim()).to_ascii_lowercase()));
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
            ';' if !quoted => parts.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    parts.push(current);
    parts
}

fn unquote(value: &str) -> &str {
    match value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        Some(inner) => inner,
        None => value,
    }
}
