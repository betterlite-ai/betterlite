use std::str;
#[derive(Clone, Copy)]
pub(super) enum Mode {
    Replace,
    Strict,
}
impl Mode {
    pub(super) const fn invalid(self) -> Option<char> {
        match self {
            Self::Replace => Some(char::REPLACEMENT_CHARACTER),
            Self::Strict => None,
        }
    }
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
struct EscapeParser<'body> {
    body: &'body [u8],
    raw: bool,
    mode: Mode,
}
impl EscapeParser<'_> {
    fn decode(&self, slash: usize) -> Option<(usize, String)> {
        let kind_index = slash.saturating_add(1_usize);
        let Some(&kind) = self.body.get(kind_index) else {
            return self.eof_decode(kind_index);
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
    fn eof_decode(&self, kind_index: usize) -> Option<(usize, String)> {
        if self.raw {
            return Some((kind_index, "\\".to_owned()));
        }
        match self.mode {
            Mode::Replace => Some((kind_index, "\u{fffd}".to_owned())),
            Mode::Strict => None,
        }
    }
    fn digit_text(&self, start: usize, spec: Digits) -> Option<(usize, String)> {
        let (next, decoded) = digit_escape(self.body, start, spec, self.mode);
        let ch = decoded?;
        Some((next, ch.to_string()))
    }
    fn literal(&self, kind: u8, after: usize) -> (usize, String) {
        if !self.raw
            && let Some(ch) = SIMPLE_KEYS
                .find(char::from(kind))
                .and_then(|position| SIMPLE_VALUES.chars().nth(position))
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
}
pub(super) fn esc_text(body: &[u8], raw: bool, mode: Mode) -> Option<String> {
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
