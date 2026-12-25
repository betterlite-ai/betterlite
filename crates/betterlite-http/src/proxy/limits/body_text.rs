use std::mem;
use std::str;

use betterlite_models::fetch_policy::encoding::{Endian, utf32, utf32_bom};
use encoding_rs::{Encoding, UTF_8};
use http::HeaderMap;
use http::header::CONTENT_TYPE;

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("the UTF-32 response has no byte-order mark")]
    MissingUtf32Bom,
}

// httpx uses an incremental decoder, so a complete generic UTF-32 unit requires a mark even with errors="replace".
pub fn body_text(headers: &HeaderMap, body: &[u8]) -> Result<String, DecodeError> {
    if body.is_empty() {
        return Ok(String::new());
    }
    // HTTPX rejects non-ASCII charset names before the codec lookup normalizes separators.
    let label = charset_label(headers).filter(|name| name.is_ascii());
    let codec: Vec<_> = label
        .as_deref()
        .unwrap_or_default()
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '.')
        .filter(|part| !part.is_empty())
        .collect();
    // Only the generic codec consumes a byte-order mark. Explicit byte orders keep U+FEFF.
    let wide = match codec.as_slice() {
        ["utf", "32"] | ["utf32" | "u32"] => {
            if body.len() < 4 {
                return Ok(char::REPLACEMENT_CHARACTER.to_string());
            }
            Some(utf32_bom(body).ok_or(DecodeError::MissingUtf32Bom)?)
        }
        ["utf", "32", "le"] | ["utf", "32le"] | ["utf.32le"] => Some((body, Endian::Little)),
        ["utf", "32", "be"] | ["utf", "32be"] | ["utf.32be"] => Some((body, Endian::Big)),
        _ => None,
    };
    if let Some((bytes, endian)) = wide {
        return Ok(utf32(bytes, endian)
            .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect());
    }
    let encoding = label
        .as_deref()
        .and_then(|name| Encoding::for_label(name.as_bytes()))
        .unwrap_or(UTF_8);
    // Python's "utf-16" codec reads the byte-order mark; its explicit-endian siblings keep it as U+FEFF
    if label.as_deref() == Some("utf-16") {
        return Ok(encoding.decode(body).0.into_owned());
    }
    Ok(encoding.decode_without_bom_handling(body).0.into_owned())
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
    split_parameters(&joined)
        .into_iter()
        .skip(1)
        .find_map(|parameter| {
            let (name, value) = parameter.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("charset")
                .then(|| unquote(value.trim()).to_ascii_lowercase())
        })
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

mod tests;
