use super::codecs::Mode;
pub(super) fn decode(body: &[u8]) -> String {
    let text = decode_text(body, Mode::Replace);
    text.unwrap_or_default()
}
pub(super) fn decode_strict(body: &[u8]) -> Option<String> {
    decode_text(body, Mode::Strict)
}
fn base64_value(byte: u8) -> Option<u32> {
    let index = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        .find(char::from(byte))?;
    u32::try_from(index).ok()
}
fn decode_text(body: &[u8], mode: Mode) -> Option<String> {
    let mut text = String::new();
    let mut index = 0_usize;
    while let Some(&byte) = body.get(index) {
        index = index.saturating_add(1_usize);
        if byte == b'+' {
            index = decode_shift(body, index, &mut text, mode)?;
        } else {
            decode_plain(&mut text, byte, mode)?;
        }
    }
    Some(text)
}
fn decode_plain(text: &mut String, byte: u8, mode: Mode) -> Option<()> {
    if byte.is_ascii() {
        text.push(char::from(byte));
        return Some(());
    }
    match mode {
        Mode::Replace => {
            text.push(char::REPLACEMENT_CHARACTER);
            Some(())
        }
        Mode::Strict => None,
    }
}
fn decode_shift(body: &[u8], start: usize, text: &mut String, mode: Mode) -> Option<usize> {
    let mut index = start;
    while body
        .get(index)
        .is_some_and(|next| base64_value(*next).is_some())
    {
        index = index.saturating_add(1_usize);
    }
    let slice = body.get(start..index).unwrap_or_default();
    if body.get(index) == Some(&b'-') {
        if slice.is_empty() {
            text.push('+');
        } else {
            decode_block(slice, text, mode)?;
        }
        return Some(index.saturating_add(1_usize));
    }
    if !slice.is_empty() {
        decode_block(slice, text, mode)?;
        return Some(index);
    }
    if body.get(index).is_some() {
        return match mode {
            Mode::Replace => {
                text.push(char::REPLACEMENT_CHARACTER);
                Some(index.saturating_add(1_usize))
            }
            Mode::Strict => None,
        };
    }
    Some(index)
}
fn decode_block(block: &[u8], text: &mut String, mode: Mode) -> Option<()> {
    let mut bits = 0_u32;
    let mut count = 0_u32;
    let mut units = Vec::new();
    for &byte in block {
        bits = bits
            .wrapping_shl(6)
            .wrapping_add(base64_value(byte).unwrap_or_default());
        count = count.saturating_add(6_u32);
        if count >= 16_u32 {
            let shift = count.saturating_sub(16_u32);
            units.push(u16::try_from(bits.wrapping_shr(shift) & 0xFFFF_u32).unwrap_or_default());
            bits &= 1_u32.wrapping_shl(shift).wrapping_sub(1_u32);
            count = shift;
        }
    }
    if count != 0_u32 && (count > 4_u32 || bits != 0_u32) {
        match mode {
            Mode::Replace => units.push(0xFFFD_u16),
            Mode::Strict => return None,
        }
    }
    for result in char::decode_utf16(units) {
        match result.ok() {
            Some(ch) => text.push(ch),
            None => match mode {
                Mode::Replace => text.push(char::REPLACEMENT_CHARACTER),
                Mode::Strict => return None,
            },
        }
    }
    Some(())
}
