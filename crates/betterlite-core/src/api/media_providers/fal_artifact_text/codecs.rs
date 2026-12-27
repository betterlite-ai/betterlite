use super::decode_with_label;
use std::str;
const SIMPLE_KEYS: &str = "abfnrtv\\'\"";
const SIMPLE_VALUES: &str = "\x07\x08\x0c\n\r\t\x0b\\'\"";
fn digits(body: &[u8], start: usize, count: usize, radix: u32, partial: bool) -> (usize, char) {
    let slice = body.get(start..).unwrap_or_default();
    let predicate = |byte: &&u8| char::from(**byte).is_digit(radix);
    let used = slice.iter().take(count).take_while(predicate).count();
    let literal = slice
        .get(..used)
        .and_then(|bytes| str::from_utf8(bytes).ok());
    let value = literal.and_then(|digits| u32::from_str_radix(digits, radix).ok());
    let ch = value
        .filter(|_| partial || used == count)
        .and_then(char::from_u32);
    (start.saturating_add(used), ch.unwrap_or('\u{fffd}'))
}
fn named_space(rest: &[u8]) -> bool {
    rest.get(..7)
        .is_some_and(|name| name.eq_ignore_ascii_case(b"{SPACE}"))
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
        let position = SIMPLE_KEYS.find(char::from(kind));
        let simple = position.and_then(|slot| SIMPLE_VALUES.chars().nth(slot));
        let space = !raw && body.get(start..).is_some_and(named_space);
        let (next, ch) = match kind {
            b'x' if !raw => digits(body, start, 2, 16, false),
            b'u' => digits(body, start, 4, 16, false),
            b'U' => digits(body, start, 8, 16, false),
            b'0'..=b'7' if !raw => digits(body, index, 3, 8, true),
            b'N' if space => (start.saturating_add(7), ' '),
            _ if !raw && simple.is_some() => (start, simple.unwrap_or_default()),
            _ => {
                text.extend(['\\', char::from(kind)]);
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
    let (mut text, mut gb, mut rest) = (String::new(), false, body);
    while !rest.is_empty() {
        rest = hz_step(&mut gb, rest, &mut text);
    }
    text
}
fn hz_step<'rest>(gb: &mut bool, rest: &'rest [u8], text: &mut String) -> &'rest [u8] {
    let Some((&byte, tail)) = rest.split_first() else {
        return rest;
    };
    let (step, out, mode) = match (*gb, byte, tail.first().copied()) {
        (false, b'~', Some(b'\n')) | (true, b'~', Some(b'}')) => (2, None, false),
        (false, b'~', Some(b'{')) => (2, None, true),
        (false, b'~', Some(b'~')) => (2, Some('~'), false),
        (false, b'~' | 0x80_u8..=0xff_u8, _) => (1, Some('\u{fffd}'), false),
        (false, 0..=0x7f, _) => (1, Some(char::from(byte)), false),
        (true, 0x21_u8..=0x77_u8, Some(partner @ 0x21_u8..=0x7e_u8)) => {
            let bytes = [byte | 0x80_u8, partner | 0x80_u8];
            let decoded = decode_with_label("gb2312", &bytes).unwrap_or_default();
            (2, Some(decoded.chars().next().unwrap_or('\u{fffd}')), true)
        }
        (true, ..) => (1, Some('\u{fffd}'), true),
    };
    *gb = mode;
    text.extend(out);
    rest.get(step..).unwrap_or_default()
}
pub(super) fn iso(body: &[u8], codec: &str) -> String {
    let (mut output, mut offset) = (String::new(), 0_usize);
    while offset < body.len() {
        let step = iso_step(codec, body.get(offset..).unwrap_or_default(), &mut output);
        offset = offset.saturating_add(step);
    }
    output
}
fn iso_step(codec: &str, tail: &[u8], output: &mut String) -> usize {
    let mut emit = |ch: char| {
        output.push(ch);
        1_usize
    };
    match tail {
        [0x1b_u8, b'(', b'B' | b'J' | b'I', ..]
        | [0x1b_u8, b'$', b'@' | b'B', ..]
        | [0x1b_u8, b'.', b'A' | b'F', ..] => 3,
        [0x1b_u8, b'$', b'(' | b')', _, ..] => 4,
        [0x1b_u8, b'N', ..] => 2,
        [0x1b_u8] => emit(char::REPLACEMENT_CHARACTER),
        [0x0e_u8 | 0x0f_u8, ..] if codec == "iso2022_kr" => 1,
        [symbol @ 0..=0x7f, ..] => emit(char::from(*symbol)),
        _ => emit('\u{fffd}'),
    }
}
