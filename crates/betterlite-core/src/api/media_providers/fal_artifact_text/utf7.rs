use super::codecs::Mode;
fn base64_value(byte: u8) -> Option<u32> {
    let index = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        .find(char::from(byte))?;
    u32::try_from(index).ok()
}
pub(super) fn decode_text(body: &[u8], mode: Mode) -> Option<String> {
    let mut text = String::new();
    let mut index = 0_usize;
    while let Some(&byte) = body.get(index) {
        index = index.saturating_add(1_usize);
        if byte == b'+' {
            index = decode_shift(body, index, &mut text, mode)?;
        } else if byte.is_ascii() {
            text.push(char::from(byte));
        } else {
            text.push(mode.invalid()?);
        }
    }
    Some(text)
}

fn decode_shift(body: &[u8], start: usize, text: &mut String, mode: Mode) -> Option<usize> {
    let tail = body.get(start..)?;
    let length = tail
        .iter()
        .take_while(|&&byte| base64_value(byte).is_some())
        .count();
    let end = start.checked_add(length)?;
    let terminator = body.get(end).copied();
    if length == 0_usize {
        match terminator {
            Some(b'-') => text.push('+'),
            Some(_) => text.push(mode.invalid()?),
            None => return Some(end),
        }
        return end.checked_add(1_usize);
    }
    let block = tail.get(..length)?;
    let malformed = decode_block(block, terminator, text, mode)?;
    // CPython consumes any terminator on a shift error, but only '-' on success.
    let consumed = terminator.is_some() && (malformed || terminator == Some(b'-'));
    end.checked_add(usize::from(consumed))
}

fn decode_block(
    block: &[u8],
    terminator: Option<u8>,
    text: &mut String,
    mode: Mode,
) -> Option<bool> {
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
    let malformed = count >= 6_u32 || bits != 0_u32;
    // A pending high surrogate is discarded on a shift error or a non-ASCII terminator.
    if (malformed || terminator.is_some_and(|byte| !byte.is_ascii()))
        && matches!(units.last(), Some(0xd800..=0xdbff))
    {
        units.pop();
    }
    for result in char::decode_utf16(units) {
        text.push(result.ok().or_else(|| mode.invalid())?);
    }
    if malformed {
        text.push(mode.invalid()?);
    }
    Some(malformed)
}
