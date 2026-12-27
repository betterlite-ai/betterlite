use betterlite_http::proxy::limits::body_text::{DecodeError, body_text};
use http::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use std::str;
mod codecs;
mod gb2312;
mod iso2022;
pub(crate) mod parameter;
pub(crate) mod punycode;
mod tables;
mod tests;
mod utf7;
use tables::{CODEC_ALIASES, CODEC_MODULES, SINGLE_BYTE_MODULES, SINGLE_BYTE_TABLES};
const CODEC_LABELS: &str = "utf_16=utf-16 utf_16_le=utf-16le utf_16_be=utf-16be utf_32=utf-32 utf_32_le=utf-32le utf_32_be=utf-32be iso2022_jp=iso-2022-jp cp932=windows-31j cp949=windows-949 cp950=big5 big5hkscs=big5-hkscs euc_jis_2004=euc-jp euc_jisx0213=euc-jp shift_jis_2004=shift-jis shift_jisx0213=shift-jis";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FatalCodecError;
pub(crate) fn decode_artifact(label: &str, body: &[u8]) -> Result<String, DecodeError> {
    if body.is_empty() {
        return Ok(String::new());
    }
    let Some(module) = resolve_codec(label) else {
        return body_text(&HeaderMap::new(), body);
    };
    decode_module(module, body)
}
type DecodeFn = fn(&[u8]) -> Result<String, DecodeError>;
const NON_TEXT_NAMES: &str =
    "base64_codec bz2_codec hex_codec idna quopri_codec rot_13 undefined uu_codec zlib_codec";
const LATIN: DecodeFn = |body| Ok(body.iter().map(|&byte| char::from(byte)).collect());
const EXACT_CODECS: &[(&str, DecodeFn)] = &[
    ("ascii", |body| Ok(decode_ascii(body))),
    ("charmap", LATIN),
    ("latin_1", LATIN),
    ("utf_16", decode_utf16),
    ("utf_7", |body| {
        Ok(utf7::decode_text(body, codecs::Mode::Replace).unwrap_or_default())
    }),
    ("utf_8", |body| body_text(&HeaderMap::new(), body)),
    ("utf_8_sig", |body| {
        body_text(&HeaderMap::new(), body)
            .map(|text| text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
    }),
    ("gb2312", |body| {
        Ok(gb2312::decode(body, gb2312::State::Gb2312, codecs::Mode::Replace).unwrap_or_default())
    }),
    ("hz", |body| {
        Ok(gb2312::decode(body, gb2312::State::Ascii, codecs::Mode::Replace).unwrap_or_default())
    }),
    ("unicode_escape", |body| {
        Ok(codecs::esc_text(body, false, codecs::Mode::Replace).unwrap_or_default())
    }),
    ("raw_unicode_escape", |body| {
        Ok(codecs::esc_text(body, true, codecs::Mode::Replace).unwrap_or_default())
    }),
    ("punycode", |body| {
        Ok(punycode::decode_punycode_text(body, codecs::Mode::Replace).unwrap_or_default())
    }),
    ("johab", |body| Ok(decode_ascii(body))),
];
fn decode_module(module: &str, body: &[u8]) -> Result<String, DecodeError> {
    if NON_TEXT_NAMES.split_whitespace().any(|name| name == module) {
        return Err(DecodeError::MissingUtf32Bom);
    }
    if module == "iso2022_kr" || module == "iso2022_jp" || module.starts_with("iso2022_jp_") {
        return match iso2022::iso_text(body, module, codecs::Mode::Replace) {
            Ok(Some(text)) => Ok(text),
            Ok(None) | Err(FatalCodecError) => Err(DecodeError::MissingUtf32Bom),
        };
    }
    if let Some(entry) = EXACT_CODECS.iter().find(|entry| entry.0 == module) {
        return (entry.1)(body);
    }
    if let Some(text) = decode_single_byte(module, body) {
        return Ok(text);
    }
    let label =
        table_lookup(CODEC_LABELS, module).map_or_else(|| module.replace('_', "-"), str::to_owned);
    decode_with_label(&label, body)
}
fn decode_ascii(body: &[u8]) -> String {
    body.iter()
        .map(|&byte| char::from(byte))
        .map(|ch| if ch.is_ascii() { ch } else { '\u{fffd}' })
        .collect()
}
fn normalize_encoding(label: &str) -> String {
    let (mut normalized, mut punct) = (String::new(), false);
    for ch in label.chars() {
        let separator = !ch.is_ascii_alphanumeric() && ch != '.';
        if !separator && punct && !normalized.is_empty() {
            normalized.push('_');
        }
        if !separator {
            normalized.push(ch.to_ascii_lowercase());
        }
        punct = separator;
    }
    normalized
}
fn table_lookup(table: &'static str, key: &str) -> Option<&'static str> {
    table
        .split_whitespace()
        .find_map(|entry| entry.strip_prefix(key)?.strip_prefix('='))
}
fn known_module(name: &str) -> Option<&'static str> {
    CODEC_MODULES
        .split_whitespace()
        .find(|module| *module == name)
}
pub(crate) fn resolve_codec(label: &str) -> Option<&'static str> {
    let normalized = normalize_encoding(label);
    let alias = table_lookup(CODEC_ALIASES, &normalized)
        .or_else(|| table_lookup(CODEC_ALIASES, &normalized.replace('.', "_")));
    alias.or_else(|| {
        (!normalized.contains('.'))
            .then_some(known_module(&normalized))
            .flatten()
    })
}
fn decode_with_label(label: &str, body: &[u8]) -> Result<String, DecodeError> {
    let Ok(value) = HeaderValue::from_str(&format!("text/plain; charset={label}")) else {
        return body_text(&HeaderMap::new(), body);
    };
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, value);
    body_text(&headers, body)
}
fn decode_utf16(body: &[u8]) -> Result<String, DecodeError> {
    match body {
        [0xFF_u8, 0xFE, rest @ ..] => decode_with_label("utf-16le", rest),
        [0xFE_u8, 0xFF, rest @ ..] => decode_with_label("utf-16be", rest),
        [_] => Ok(char::REPLACEMENT_CHARACTER.to_string()),
        _ => Err(DecodeError::MissingUtf32Bom),
    }
}
fn single_byte_offset(module: &str) -> Option<usize> {
    let position = SINGLE_BYTE_MODULES
        .split_whitespace()
        .position(|name| name == module)?;
    Some(position.saturating_mul(256_usize))
}
fn decode_single_byte(module: &str, body: &[u8]) -> Option<String> {
    let offset = single_byte_offset(module)?;
    let mut text = String::new();
    for &byte in body {
        text.push(
            SINGLE_BYTE_TABLES
                .chars()
                .nth(offset.saturating_add(usize::from(byte)))
                .unwrap_or(char::REPLACEMENT_CHARACTER),
        );
    }
    Some(text)
}
