use super::decode_with_label;
use std::str;
#[derive(Clone, Copy)]
pub(super) enum Mode {
    Replace,
    Strict,
}
#[derive(Clone, Copy)]
struct Digits {
    count: usize,
    radix: u32,
    partial: bool,
}
const HEX_TWO: Digits = Digits {
    count: 2_usize,
    radix: 16_u32,
    partial: false,
};
const HEX_FOUR: Digits = Digits {
    count: 4_usize,
    radix: 16_u32,
    partial: false,
};
const HEX_EIGHT: Digits = Digits {
    count: 8_usize,
    radix: 16_u32,
    partial: false,
};
const OCTAL_THREE: Digits = Digits {
    count: 3_usize,
    radix: 8_u32,
    partial: true,
};
const SIMPLE_KEYS: &str = "abfnrtv\\'\"";
const SIMPLE_VALUES: &str = "\x07\x08\x0c\n\r\t\x0b\\'\"";
fn digit_escape(body: &[u8], start: usize, spec: Digits, mode: Mode) -> (usize, Option<char>) {
    let slice = body.get(start..).unwrap_or_default();
    let predicate = |byte: &&u8| char::from(**byte).is_digit(spec.radix);
    let used = slice.iter().take(spec.count).take_while(predicate).count();
    let next = start.saturating_add(used);
    let literal = slice
        .get(..used)
        .and_then(|bytes| str::from_utf8(bytes).ok());
    let value = literal.and_then(|text| u32::from_str_radix(text, spec.radix).ok());
    let complete = spec.partial || used == spec.count;
    let parsed = if complete {
        value.and_then(char::from_u32)
    } else {
        None
    };
    match parsed {
        Some(ch) => (next, Some(ch)),
        None => match mode {
            Mode::Replace => (next, Some(char::REPLACEMENT_CHARACTER)),
            Mode::Strict => (next, None),
        },
    }
}
fn simple_escape(kind: u8) -> Option<char> {
    let position = SIMPLE_KEYS.find(char::from(kind))?;
    SIMPLE_VALUES.chars().nth(position)
}
struct EscapeParser<'body> {
    body: &'body [u8],
    raw: bool,
    mode: Mode,
}
impl EscapeParser<'_> {
    fn decode(&self, slash: usize) -> Option<(usize, String)> {
        let kind_index = slash.saturating_add(1_usize);
        let Some(&kind) = self.body.get(kind_index) else {
            return self.trailing(slash);
        };
        let after = kind_index.saturating_add(1_usize);
        if !self.raw && kind == b'\n' {
            return Some((after, String::new()));
        }
        match kind {
            b'x' if !self.raw => self.digit_text(after, HEX_TWO),
            b'u' => self.digit_text(after, HEX_FOUR),
            b'U' => self.digit_text(after, HEX_EIGHT),
            b'0'..=b'7' if !self.raw => self.digit_text(kind_index, OCTAL_THREE),
            b'N' if !self.raw => self.named(after),
            _ => Some(self.literal(kind, after)),
        }
    }
    fn digit_text(&self, start: usize, spec: Digits) -> Option<(usize, String)> {
        let (next, decoded) = digit_escape(self.body, start, spec, self.mode);
        let ch = decoded?;
        Some((next, ch.to_string()))
    }
    fn literal(&self, kind: u8, after: usize) -> (usize, String) {
        if !self.raw
            && let Some(ch) = simple_escape(kind)
        {
            return (after, ch.to_string());
        }
        let mut text = String::from("\\");
        text.push(char::from(kind));
        (after, text)
    }
    fn named(&self, after: usize) -> Option<(usize, String)> {
        let rest = self.body.get(after..).unwrap_or_default();
        if rest
            .get(..7_usize)
            .is_some_and(|word| word.eq_ignore_ascii_case(b"{SPACE}"))
        {
            let next = after.saturating_add(7_usize);
            return Some((next, " ".to_owned()));
        }
        match self.mode {
            Mode::Strict => None,
            Mode::Replace => Some((after, "\\N".to_owned())),
        }
    }
    fn trailing(&self, slash: usize) -> Option<(usize, String)> {
        let next = slash.saturating_add(1_usize);
        match self.mode {
            Mode::Replace => {
                let value = if self.raw { "\\" } else { "\u{fffd}" };
                Some((next, value.to_owned()))
            }
            Mode::Strict => self.raw.then(|| (next, "\\".to_owned())),
        }
    }
}
fn esc_text(body: &[u8], raw: bool, mode: Mode) -> Option<String> {
    let parser = EscapeParser { body, raw, mode };
    let (mut text, mut index) = (String::new(), 0_usize);
    while let Some(&byte) = body.get(index) {
        if byte != b'\\' {
            text.push(char::from(byte));
            index = index.saturating_add(1_usize);
            continue;
        }
        let (next, decoded) = parser.decode(index)?;
        text.push_str(&decoded);
        index = next;
    }
    Some(text)
}
pub(super) fn esc(body: &[u8], raw: bool) -> String {
    let text = esc_text(body, raw, Mode::Replace);
    text.unwrap_or_default()
}
pub(super) fn esc_strict(body: &[u8], raw: bool) -> Option<String> {
    esc_text(body, raw, Mode::Strict)
}
pub(super) fn hz(body: &[u8]) -> String {
    let text = hz_text(body, Mode::Replace);
    text.unwrap_or_default()
}
pub(super) fn hz_strict(body: &[u8]) -> Option<String> {
    hz_text(body, Mode::Strict)
}
fn hz_text(body: &[u8], mode: Mode) -> Option<String> {
    let (mut text, mut gb, mut rest) = (String::new(), false, body);
    while !rest.is_empty() {
        rest = hz_step(&mut gb, rest, &mut text, mode)?;
    }
    Some(text)
}
fn hz_step<'rest>(
    gb: &mut bool,
    rest: &'rest [u8],
    text: &mut String,
    mode: Mode,
) -> Option<&'rest [u8]> {
    let (&byte, tail) = rest.split_first()?;
    let (step, out, next_gb) = match (*gb, byte, tail.first().copied()) {
        (false, b'~', Some(b'\n')) | (true, b'~', Some(b'}')) => (2_usize, None, false),
        (false, b'~', Some(b'{')) => (2_usize, None, true),
        (false, b'~', Some(b'~')) => (2_usize, Some('~'), false),
        (false, b'~' | 0x80_u8..=0xff_u8, _) => match mode {
            Mode::Replace => (1_usize, Some('\u{fffd}'), false),
            Mode::Strict => return None,
        },
        (false, 0..=0x7f, _) => (1_usize, Some(char::from(byte)), false),
        (true, 0x21_u8..=0x77_u8, Some(partner @ 0x21_u8..=0x7e_u8)) => {
            let bytes = [
                byte.saturating_add(0x80_u8),
                partner.saturating_add(0x80_u8),
            ];
            let decoded = decode_with_label("gb2312", &bytes).unwrap_or_default();
            let single = decoded.chars().count() == 1_usize;
            let ch = decoded.chars().next().unwrap_or('\u{fffd}');
            if matches!(mode, Mode::Strict) && !single {
                return None;
            }
            if matches!(mode, Mode::Strict) && ch == '\u{fffd}' {
                return None;
            }
            (2_usize, Some(ch), true)
        }
        (true, ..) => match mode {
            Mode::Replace => (1_usize, Some('\u{fffd}'), true),
            Mode::Strict => return None,
        },
    };
    *gb = next_gb;
    text.extend(out);
    rest.get(step..)
}
pub(super) fn iso(body: &[u8], codec: &str) -> String {
    let text = iso_text(body, codec, Mode::Replace);
    text.unwrap_or_default()
}
pub(super) fn iso_strict(body: &[u8], codec: &str) -> Option<String> {
    iso_text(body, codec, Mode::Strict)
}
fn iso_text(body: &[u8], codec: &str, mode: Mode) -> Option<String> {
    let (mut output, mut offset) = (String::new(), 0_usize);
    while offset < body.len() {
        let tail = body.get(offset..).unwrap_or_default();
        let step = iso_step(codec, tail, &mut output, mode)?;
        offset = offset.saturating_add(step);
    }
    Some(output)
}
fn iso_step(codec: &str, tail: &[u8], output: &mut String, mode: Mode) -> Option<usize> {
    let mut emit = |ch: char| {
        output.push(ch);
        1_usize
    };
    match tail {
        [0x1b_u8, b'(', b'B' | b'J' | b'I', ..]
        | [0x1b_u8, b'$', b'@' | b'B', ..]
        | [0x1b_u8, b'.', b'A' | b'F', ..] => Some(3_usize),
        [0x1b_u8, b'$', b'(' | b')', _, ..] => Some(4_usize),
        [0x1b_u8, b'N', ..] => Some(2_usize),
        [0x1b_u8] | [0x1b_u8, b'(' | b'$' | b'.', ..] => match mode {
            Mode::Replace => Some(emit(char::REPLACEMENT_CHARACTER)),
            Mode::Strict => None,
        },
        [0x0e_u8 | 0x0f_u8, ..] if codec == "iso2022_kr" => Some(1_usize),
        [symbol @ 0..=0x7f, ..] => Some(emit(char::from(*symbol))),
        _ => match mode {
            Mode::Replace => Some(emit('\u{fffd}')),
            Mode::Strict => None,
        },
    }
}
