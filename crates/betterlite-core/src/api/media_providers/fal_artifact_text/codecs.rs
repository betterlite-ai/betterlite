use super::decode_with_label;
use idna::punycode::decode_to_string;
use std::str;
const SIMPLE_KEYS: &str = "abfnrtv\\'\"";
const SIMPLE_VALUES: &str = "\x07\x08\x0c\n\r\t\x0b\\'\"";
fn simple(kind: u8) -> Option<char> {
    let slot = SIMPLE_KEYS.as_bytes().iter().position(|&key| key == kind)?;
    SIMPLE_VALUES.as_bytes().get(slot).copied().map(char::from)
}
fn digits(body: &[u8], start: usize, count: usize, radix: u32, partial: bool) -> (usize, char) {
    let slice = body.get(start..).unwrap_or_default();
    let test = |byte: &&u8| char::from(**byte).is_digit(radix);
    let used = slice.iter().take(count).take_while(test).count();
    let text = slice
        .get(..used)
        .and_then(|bytes| str::from_utf8(bytes).ok());
    let value = text.and_then(|digits| u32::from_str_radix(digits, radix).ok());
    let ch = value
        .filter(|_| partial || used == count)
        .and_then(char::from_u32);
    (start.saturating_add(used), ch.unwrap_or('\u{fffd}'))
}
pub(super) fn esc(body: &[u8], raw: bool) -> String {
    let (mut text, mut index) = (String::new(), 0_usize);
    while let Some(&byte) = body.get(index) {
        index = index.saturating_add(1);
        if byte != b'\\' {
            text.push(char::from(byte));
            continue;
        }
        let Some(&kind) = body.get(index) else {
            text.push(if raw { '\\' } else { '\u{fffd}' });
            continue;
        };
        let start = index.saturating_add(1);
        if !raw && kind == b'\n' {
            index = start;
            continue;
        }
        let (next, ch) = match kind {
            b'x' if !raw => digits(body, start, 2, 16, false),
            b'u' => digits(body, start, 4, 16, false),
            b'U' => digits(body, start, 8, 16, false),
            b'0'..=b'7' if !raw => digits(body, index, 3, 8, true),
            b'N' if !raw && body.get(start..).is_some_and(|t| t.starts_with(b"{SPACE}")) => {
                (start.saturating_add(7), ' ')
            }
            _ if !raw && simple(kind).is_some() => (start, simple(kind).unwrap_or_default()),
            _ => {
                text.push('\\');
                text.push(char::from(kind));
                index = start;
                continue;
            }
        };
        text.push(ch);
        index = next;
    }
    text
}
pub(super) fn hz(body: &[u8]) -> String {
    let (mut text, mut gb, mut index) = (String::new(), false, 0_usize);
    while let Some(&byte) = body.get(index) {
        let next = body.get(index.saturating_add(1)).copied();
        let (step, out, mode) = match (gb, byte, next) {
            (false, b'~', Some(b'\n')) => (2, None, false),
            (false, b'~', Some(b'{')) => (2, None, true),
            (false, b'~', Some(b'~')) => (2, Some('~'), false),
            (false, b'~' | 0x80_u8..=0xff_u8, _) => (1, Some('\u{fffd}'), false),
            (false, 0..=0x7f, _) => (1, Some(char::from(byte)), false),
            (true, b'~', Some(b'}')) => (2, None, false),
            (true, 0x21_u8..=0x77_u8, Some(trail @ 0x21_u8..=0x7e_u8)) => {
                let bytes = [byte | 0x80_u8, trail | 0x80_u8];
                let decoded = decode_with_label("gb2312", &bytes).unwrap_or_default();
                (2, Some(decoded.chars().next().unwrap_or('\u{fffd}')), true)
            }
            (true, ..) => (1, Some('\u{fffd}'), true),
        };
        gb = mode;
        index = index.saturating_add(step);
        text.extend(out);
    }
    text
}
pub(super) fn puny(body: &[u8]) -> String {
    decode_to_string(str::from_utf8(body).unwrap_or_default()).unwrap_or_default()
}
pub(super) fn iso(body: &[u8]) -> String {
    let (mut text, mut index) = (String::new(), 0_usize);
    while let Some(&byte) = body.get(index) {
        if byte == 0x1b_u8 {
            let tail = body.get(index.saturating_add(1)..).unwrap_or_default();
            let (step, out) = match tail {
                [b'(', b'B' | b'J' | b'I', ..]
                | [b'$', b'@' | b'B', ..]
                | [b'.', b'A' | b'F', ..] => (2, None),
                [b'$', b'(' | b')', _, ..] => (3, None),
                [b'N', ..] => (1, None),
                [] => (0, Some('\u{fffd}')),
                _ => (0, Some('\u{1b}')),
            };
            text.extend(out);
            index = index.saturating_add(1).saturating_add(step);
            continue;
        }
        match byte {
            0x0e_u8 | 0x0f_u8 => {}
            0..=0x7f => text.push(char::from(byte)),
            _ => text.push('\u{fffd}'),
        }
        index = index.saturating_add(1);
    }
    text
}
