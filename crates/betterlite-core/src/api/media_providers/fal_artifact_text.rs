use betterlite_http::proxy::limits::body_text::{DecodeError, body_text};
use http::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use idna::punycode::decode_to_string;
use std::str;
mod codecs;
mod tables;
use tables::{CODEC_ALIASES, CODEC_MODULES, SINGLE_BYTE_MODULES, SINGLE_BYTE_TABLES};
const CODEC_LABELS: &str = "utf_16=utf-16 utf_16_le=utf-16le utf_16_be=utf-16be utf_32=utf-32 utf_32_le=utf-32le utf_32_be=utf-32be iso2022_jp=iso-2022-jp cp932=windows-31j cp949=windows-949 cp950=big5 big5hkscs=big5-hkscs euc_jis_2004=euc-jp euc_jisx0213=euc-jp shift_jis_2004=shift-jis shift_jisx0213=shift-jis";
pub(crate) fn decode_artifact(label: &str, body: &[u8]) -> Result<String, DecodeError> {
    if body.is_empty() {
        return Ok(String::new());
    }
    let Some(module) = resolve_codec(label) else {
        return body_text(&HeaderMap::new(), body);
    };
    decode_module(module, body)
}
pub(crate) fn decode_parameter(label: &str, body: &[u8]) -> Option<String> {
    let (divisor, fallback) = match resolve_codec(label) {
        Some("utf_16" | "utf_16_le" | "utf_16_be") => (2_usize, "utf_16le"),
        #[cfg(target_endian = "little")]
        Some("utf_32" | "utf_32_le" | "utf_32_be") => (4_usize, "utf_32le"),
        #[cfg(target_endian = "big")]
        Some("utf_32" | "utf_32_le" | "utf_32_be") => (4_usize, "utf_32be"),
        _ => (1_usize, label),
    };
    if !body.len().is_multiple_of(divisor) {
        return None;
    }
    decode_artifact(label, body)
        .or_else(|_decode| decode_artifact(fallback, body))
        .ok()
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
    ("utf_7", |body| Ok(decode_utf7(body))),
    ("utf_8", |body| body_text(&HeaderMap::new(), body)),
    ("utf_8_sig", |body| {
        body_text(&HeaderMap::new(), body)
            .map(|text| text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
    }),
    ("hz", |body| Ok(codecs::hz(body))),
    ("unicode_escape", |body| Ok(codecs::esc(body, false))),
    ("raw_unicode_escape", |body| Ok(codecs::esc(body, true))),
    ("punycode", |body| Ok(decode_punycode(body))),
    ("johab", |body| Ok(decode_ascii(body))),
];
fn decode_punycode(body: &[u8]) -> String {
    let text = str::from_utf8(body).unwrap_or_default();
    let prefix = |cut: usize| text.get(..cut).and_then(decode_to_string);
    decode_to_string(text)
        .or_else(|| text.char_indices().rev().find_map(|(cut, _)| prefix(cut)))
        .unwrap_or_default()
}
fn decode_module(module: &str, body: &[u8]) -> Result<String, DecodeError> {
    if NON_TEXT_NAMES.split_whitespace().any(|name| name == module) {
        return Err(DecodeError::MissingUtf32Bom);
    }
    if module == "iso2022_kr" || module.starts_with("iso2022_jp_") {
        return Ok(codecs::iso(body, module));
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
fn resolve_codec(label: &str) -> Option<&'static str> {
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
fn decode_single_byte(module: &str, body: &[u8]) -> Option<String> {
    let offset = SINGLE_BYTE_MODULES
        .split_whitespace()
        .position(|name| name == module)?
        .saturating_mul(256_usize);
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
fn base64_value(byte: u8) -> Option<u32> {
    let index = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        .find(char::from(byte))?;
    u32::try_from(index).ok()
}
fn decode_utf7(body: &[u8]) -> String {
    let mut text = String::new();
    let mut index = 0_usize;
    while let Some(&byte) = body.get(index) {
        index = index.saturating_add(1);
        if byte != b'+' {
            if byte < 0x80_u8 {
                text.push(char::from(byte));
            } else {
                text.push(char::REPLACEMENT_CHARACTER);
            }
            continue;
        }
        let start = index;
        while body
            .get(index)
            .is_some_and(|next| base64_value(*next).is_some())
        {
            index = index.saturating_add(1);
        }
        let slice = body.get(start..index).unwrap_or_default();
        if body.get(index) == Some(&b'-') {
            index = index.saturating_add(1);
            if slice.is_empty() {
                text.push('+');
            } else {
                decode_utf7_block(slice, &mut text);
            }
        } else if !slice.is_empty() {
            decode_utf7_block(slice, &mut text);
        } else if body.get(index).is_some() {
            text.push(char::REPLACEMENT_CHARACTER);
            index = index.saturating_add(1);
        } else {
            break;
        }
    }
    text
}
fn decode_utf7_block(block: &[u8], text: &mut String) {
    let mut bits = 0_u32;
    let mut count = 0_u32;
    let mut units = Vec::new();
    for &byte in block {
        bits = bits.wrapping_shl(6) | base64_value(byte).unwrap_or_default();
        count = count.saturating_add(6);
        if count >= 16_u32 {
            let shift = count.saturating_sub(16_u32);
            units.push(u16::try_from(bits.wrapping_shr(shift) & 0xFFFF_u32).unwrap_or_default());
            bits &= 1_u32.wrapping_shl(shift).wrapping_sub(1_u32);
            count = shift;
        }
    }
    if count != 0_u32 && (count > 4_u32 || bits != 0_u32) {
        units.push(0xFFFD_u16);
    }
    for result in char::decode_utf16(units) {
        text.push(result.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
}
