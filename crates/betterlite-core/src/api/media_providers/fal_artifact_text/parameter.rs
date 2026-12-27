use super::codecs;
use super::punycode;
use super::tables::SINGLE_BYTE_TABLES;
use super::utf7;
use super::{CODEC_LABELS, NON_TEXT_NAMES, decode_with_label, single_byte_offset, table_lookup};
use std::str;
pub(super) fn decode(module: &str, body: &[u8]) -> Option<String> {
    if NON_TEXT_NAMES.split_whitespace().any(|name| name == module) {
        return None;
    }
    match module {
        "ascii" | "johab" => decode_ascii_strict(body),
        "charmap" | "latin_1" => Some(body.iter().map(|&byte| char::from(byte)).collect()),
        "utf_16" | "utf_16_le" | "utf_16_be" => decode_utf16_strict(module, body),
        "utf_32" | "utf_32_le" | "utf_32_be" => decode_utf32_strict(module, body),
        "utf_7" => utf7::decode_strict(body),
        "utf_8" => str::from_utf8(body).ok().map(str::to_owned),
        "utf_8_sig" => str::from_utf8(body)
            .ok()
            .map(|text| text.strip_prefix('\u{feff}').unwrap_or(text).to_owned()),
        "hz" => codecs::hz_strict(body),
        "unicode_escape" => codecs::esc_strict(body, false),
        "raw_unicode_escape" => codecs::esc_strict(body, true),
        "punycode" => punycode::decode_strict(body),
        other if other == "iso2022_kr" || other.starts_with("iso2022_jp_") => {
            codecs::iso_strict(body, other)
        }
        _ => decode_fallback(module, body),
    }
}
fn decode_ascii_strict(body: &[u8]) -> Option<String> {
    if !body.is_ascii() {
        return None;
    }
    Some(body.iter().map(|&byte| char::from(byte)).collect())
}
fn decode_utf16_strict(module: &str, body: &[u8]) -> Option<String> {
    match (module, body) {
        ("utf_16", [0xFF_u8, 0xFE, rest @ ..]) => decode_utf16_units(rest, false),
        ("utf_16", [0xFE_u8, 0xFF, rest @ ..]) => decode_utf16_units(rest, true),
        ("utf_16", _) => decode_utf16_units(body, cfg!(target_endian = "big")),
        ("utf_16_be", _) => decode_utf16_units(body, true),
        ("utf_16_le", _) => decode_utf16_units(body, false),
        _ => None,
    }
}
fn decode_utf16_units(body: &[u8], big: bool) -> Option<String> {
    if !body.len().is_multiple_of(2_usize) {
        return None;
    }
    let mut units = Vec::new();
    for pair in body.chunks_exact(2_usize) {
        let first = pair.first().copied()?;
        let second = pair.get(1_usize).copied()?;
        let value = if big {
            u16::from_be_bytes([first, second])
        } else {
            u16::from_le_bytes([first, second])
        };
        units.push(value);
    }
    let mut text = String::new();
    for decoded in char::decode_utf16(units) {
        text.push(decoded.ok()?);
    }
    Some(text)
}
fn decode_utf32_strict(module: &str, body: &[u8]) -> Option<String> {
    match (module, body) {
        ("utf_32", [0xFF_u8, 0xFE, 0x00, 0x00, rest @ ..]) => decode_utf32_units(rest, false),
        ("utf_32", [0x00_u8, 0x00, 0xFE, 0xFF, rest @ ..]) => decode_utf32_units(rest, true),
        ("utf_32", _) => decode_utf32_units(body, cfg!(target_endian = "big")),
        ("utf_32_be", _) => decode_utf32_units(body, true),
        ("utf_32_le", _) => decode_utf32_units(body, false),
        _ => None,
    }
}
fn decode_utf32_units(body: &[u8], big: bool) -> Option<String> {
    if !body.len().is_multiple_of(4_usize) {
        return None;
    }
    let mut text = String::new();
    for group in body.chunks_exact(4_usize) {
        let bytes = [
            group.first().copied()?,
            group.get(1_usize).copied()?,
            group.get(2_usize).copied()?,
            group.get(3_usize).copied()?,
        ];
        let code = if big {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        };
        text.push(char::from_u32(code)?);
    }
    Some(text)
}
fn decode_fallback(module: &str, body: &[u8]) -> Option<String> {
    if let Some(offset) = single_byte_offset(module) {
        return decode_table_strict(offset, body);
    }
    let label =
        table_lookup(CODEC_LABELS, module).map_or_else(|| module.replace('_', "-"), str::to_owned);
    let decoded = decode_with_label(&label, body).ok()?;
    let valid = !decoded.contains(char::REPLACEMENT_CHARACTER);
    valid.then_some(decoded)
}
fn decode_table_strict(offset: usize, body: &[u8]) -> Option<String> {
    let mut text = String::new();
    for &byte in body {
        let ch = SINGLE_BYTE_TABLES
            .chars()
            .nth(offset.saturating_add(usize::from(byte)))?;
        if ch == char::REPLACEMENT_CHARACTER {
            return None;
        }
        text.push(ch);
    }
    Some(text)
}
