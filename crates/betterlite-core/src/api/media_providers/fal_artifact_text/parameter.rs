use super::FatalCodecError;
use super::codecs;
use super::gb2312;
use super::iso2022;
use super::punycode;
use super::tables::SINGLE_BYTE_TABLES;
use super::utf7;
use super::{CODEC_LABELS, NON_TEXT_NAMES, decode_with_label, single_byte_offset, table_lookup};
use std::str;
pub(crate) fn decode(module: &str, body: &[u8]) -> Result<Option<String>, FatalCodecError> {
    if NON_TEXT_NAMES.split_whitespace().any(|name| name == module) {
        return Ok(None);
    }
    match module {
        "ascii" | "johab" => Ok(decode_ascii_strict(body)),
        "charmap" | "latin_1" => Ok(Some(body.iter().map(|&byte| char::from(byte)).collect())),
        "utf_16" | "utf_16_le" | "utf_16_be" => Ok(decode_utf_strict(module, body, UtfWidth::Two)),
        "utf_32" | "utf_32_le" | "utf_32_be" => Ok(decode_utf_strict(module, body, UtfWidth::Four)),
        "utf_7" => Ok(utf7::decode_text(body, codecs::Mode::Strict)),
        "utf_8" => Ok(str::from_utf8(body).ok().map(str::to_owned)),
        "utf_8_sig" => Ok(str::from_utf8(body)
            .ok()
            .map(|text| text.strip_prefix('\u{feff}').unwrap_or(text).to_owned())),
        "gb2312" => Ok(gb2312::decode(
            body,
            gb2312::State::Gb2312,
            codecs::Mode::Strict,
        )),
        "hz" => Ok(gb2312::decode(
            body,
            gb2312::State::Ascii,
            codecs::Mode::Strict,
        )),
        "unicode_escape" => Ok(codecs::esc_text(body, false, codecs::Mode::Strict)),
        "raw_unicode_escape" => Ok(codecs::esc_text(body, true, codecs::Mode::Strict)),
        "punycode" => Ok(punycode::decode_punycode_text(body, codecs::Mode::Strict)),
        other
            if other == "iso2022_kr"
                || other == "iso2022_jp"
                || other.starts_with("iso2022_jp_") =>
        {
            iso2022::iso_text(body, other, codecs::Mode::Strict)
        }
        _ => Ok(decode_fallback(module, body)),
    }
}
fn decode_ascii_strict(body: &[u8]) -> Option<String> {
    if !body.is_ascii() {
        return None;
    }
    Some(body.iter().map(|&byte| char::from(byte)).collect())
}
#[derive(Clone, Copy)]
enum UtfWidth {
    Two,
    Four,
}
fn split_bom(body: &[u8], width: UtfWidth) -> (&[u8], bool) {
    let native_big = cfg!(target_endian = "big");
    match (width, body) {
        (UtfWidth::Two, [0xFF_u8, 0xFE, rest @ ..]) => (rest, false),
        (UtfWidth::Two, [0xFE_u8, 0xFF, rest @ ..]) => (rest, true),
        (UtfWidth::Four, [0xFF_u8, 0xFE, 0x00, 0x00, rest @ ..]) => (rest, false),
        (UtfWidth::Four, [0x00_u8, 0x00, 0xFE, 0xFF, rest @ ..]) => (rest, true),
        (UtfWidth::Two | UtfWidth::Four, _) => (body, native_big),
    }
}
fn decode_utf_strict(module: &str, body: &[u8], width: UtfWidth) -> Option<String> {
    let (rest, big) = if module == "utf_16" {
        split_bom(body, UtfWidth::Two)
    } else if module == "utf_16_be" {
        (body, true)
    } else if module == "utf_16_le" {
        (body, false)
    } else if module == "utf_32" {
        split_bom(body, UtfWidth::Four)
    } else if module == "utf_32_be" {
        (body, true)
    } else if module == "utf_32_le" {
        (body, false)
    } else {
        return None;
    };
    let unit = if matches!(width, UtfWidth::Two) {
        2_usize
    } else {
        4_usize
    };
    if !rest.len().is_multiple_of(unit) {
        return None;
    }
    decode_units(rest, width, big)
}
fn decode_units(rest: &[u8], width: UtfWidth, big: bool) -> Option<String> {
    let mut text = String::new();
    if matches!(width, UtfWidth::Two) {
        let mut units = Vec::new();
        for pair in rest.chunks_exact(2_usize) {
            let first = pair.first().copied()?;
            let second = pair.get(1_usize).copied()?;
            let value = if big {
                u16::from_be_bytes([first, second])
            } else {
                u16::from_le_bytes([first, second])
            };
            units.push(value);
        }
        for decoded in char::decode_utf16(units) {
            text.push(decoded.ok()?);
        }
    } else {
        for group in rest.chunks_exact(4_usize) {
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
