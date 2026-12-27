use super::codecs::Mode;
const JIS0208: &[u8] = include_bytes!("../fixtures/jis0208.bin");
#[derive(Clone, Copy)]
enum Codec {
    Jp,
    Jp1,
    Jp2,
    Jp3,
    Jp2004,
    JpExt,
    Kr,
}
#[derive(Clone, Copy)]
enum Charset {
    Ascii,
    Roman,
    Katakana,
    Jis0208,
    Other,
}
enum Escape {
    Valid(usize, Option<Charset>),
    Invalid(usize),
    Literal,
}
const fn codec_kind(name: &str) -> Option<Codec> {
    match name.as_bytes() {
        b"iso2022_jp" => Some(Codec::Jp),
        b"iso2022_jp_1" => Some(Codec::Jp1),
        b"iso2022_jp_2" => Some(Codec::Jp2),
        b"iso2022_jp_3" => Some(Codec::Jp3),
        b"iso2022_jp_2004" => Some(Codec::Jp2004),
        b"iso2022_jp_ext" => Some(Codec::JpExt),
        b"iso2022_kr" => Some(Codec::Kr),
        _ => None,
    }
}
const fn allowed(codec: Codec, dollar: bool, final_byte: u8) -> bool {
    match (codec, dollar) {
        (Codec::Jp | Codec::Jp1, false) => matches!(final_byte, b'B' | b'J'),
        (Codec::Jp2, false) => matches!(final_byte, b'A' | b'B' | b'F' | b'J'),
        (Codec::Jp3 | Codec::Jp2004 | Codec::Kr, false) => matches!(final_byte, b'B'),
        (Codec::JpExt, false) => matches!(final_byte, b'B' | b'I' | b'J'),
        (Codec::Jp, true) => matches!(final_byte, b'@' | b'B'),
        (Codec::Jp1 | Codec::JpExt, true) => matches!(final_byte, b'@' | b'B' | b'D'),
        (Codec::Jp2, true) => matches!(final_byte, b'@' | b'A' | b'B' | b'C' | b'D'),
        (Codec::Jp3, true) => matches!(final_byte, b'B' | b'O' | b'P'),
        (Codec::Jp2004, true) => matches!(final_byte, b'B' | b'P' | b'Q'),
        (Codec::Kr, true) => matches!(final_byte, b'C'),
    }
}
const fn designation_escape(codec: Codec, dollar: bool, final_byte: u8, span: usize) -> Escape {
    if !allowed(codec, dollar, final_byte) {
        return Escape::Invalid(span);
    }
    let target = match (dollar, final_byte) {
        (false, b'B') => Charset::Ascii,
        (false, b'J') => Charset::Roman,
        (false, b'I') => Charset::Katakana,
        (true, b'@' | b'B') => Charset::Jis0208,
        _ => Charset::Other,
    };
    Escape::Valid(span, Some(target))
}
const fn nested_escape_length(nested: &[u8]) -> usize {
    match nested {
        [0x1b_u8, b'$', b'(' | b')', _, ..] => 4_usize,
        [0x1b_u8, b'&' | b'(' | b')' | b'.' | b'$', ..] => match nested.len() {
            2_usize => 2_usize,
            _ => 3_usize,
        },
        [0x1b_u8, _, ..] => 2_usize,
        _ => 1_usize,
    }
}
fn revision_invalid_span(tail: &[u8]) -> usize {
    let mut position = 3_usize;
    loop {
        let rest = tail.get(position..).unwrap_or_default();
        let Some(offset) = rest.iter().position(|&byte| byte == 0x1b_u8) else {
            return tail.len();
        };
        let found = position.saturating_add(offset);
        let nested = tail.get(found..).unwrap_or_default();
        if matches!(nested, [0x1b_u8, b'&', b'@', ..]) {
            position = found.saturating_add(3_usize);
            continue;
        }
        return found.saturating_add(nested_escape_length(nested));
    }
}
fn revision_sequence(codec: Codec, tail: &[u8]) -> Escape {
    let jp = !matches!(codec, Codec::Kr);
    match tail {
        [0x1b_u8, b'&', b'@', 0x1b_u8, b'$', b'B', ..] if jp => {
            Escape::Valid(6_usize, Some(Charset::Jis0208))
        }
        [0x1b_u8, b'&', b'@', ..] if jp => Escape::Invalid(revision_invalid_span(tail)),
        [0x1b_u8, b'&'] => Escape::Invalid(2_usize),
        [0x1b_u8, b'&', _, ..] => Escape::Invalid(3_usize),
        _ => Escape::Literal,
    }
}
fn escape_sequence(codec: Codec, tail: &[u8]) -> Escape {
    match tail {
        [0x1b_u8] => Escape::Invalid(1_usize),
        [0x1b_u8, b'(', final_byte, ..] | [0x1b_u8, b')', final_byte, ..] => {
            designation_escape(codec, false, *final_byte, 3_usize)
        }
        [0x1b_u8, b'.', final_byte, ..] if matches!(codec, Codec::Jp2) => match *final_byte {
            b'A' | b'B' | b'F' | b'J' => Escape::Valid(3_usize, Some(Charset::Other)),
            _ => Escape::Invalid(3_usize),
        },
        [0x1b_u8, b'.', _, ..] => Escape::Invalid(3_usize),
        [0x1b_u8, b'$', b'(' | b')', final_byte, ..] => {
            designation_escape(codec, true, *final_byte, 4_usize)
        }
        [0x1b_u8, b'$', final_byte, ..] => designation_escape(codec, true, *final_byte, 3_usize),
        [0x1b_u8, b'(' | b')' | b'.' | b'$', ..] => Escape::Invalid(tail.len()),
        [0x1b_u8, b'N', ..] if matches!(codec, Codec::Jp2) => {
            if tail.len() > 2_usize {
                Escape::Valid(2_usize, None)
            } else {
                Escape::Invalid(2_usize)
            }
        }
        [0x1b_u8, b'&', ..] => revision_sequence(codec, tail),
        _ => Escape::Literal,
    }
}
fn escape_text(
    codec: Codec,
    tail: &[u8],
    mode: Mode,
    output: &mut String,
) -> Option<(usize, Option<Charset>)> {
    match escape_sequence(codec, tail) {
        Escape::Valid(span, target) => Some((span, target)),
        Escape::Invalid(span) => match mode {
            Mode::Replace => {
                output.push(char::REPLACEMENT_CHARACTER);
                Some((span, None))
            }
            Mode::Strict => None,
        },
        Escape::Literal => {
            output.push(char::from(0x1b_u8));
            Some((1_usize, None))
        }
    }
}
fn jis0208(lead: u8, trail: u8) -> Option<char> {
    let row = usize::from(lead.checked_sub(0x21_u8)?);
    let column = usize::from(trail.checked_sub(0x21_u8)?);
    let pointer = row.checked_mul(94_usize)?.checked_add(column)?;
    let start = pointer.checked_mul(2_usize)?;
    let low = *JIS0208.get(start)?;
    let high = *JIS0208.get(start.checked_add(1_usize)?)?;
    let code = u16::from_le_bytes([low, high]);
    if code == 0_u16 {
        return None;
    }
    char::from_u32(u32::from(code))
}
fn replacement(mode: Mode, output: &mut String) -> Option<()> {
    match mode {
        Mode::Replace => {
            output.push(char::REPLACEMENT_CHARACTER);
            Some(())
        }
        Mode::Strict => None,
    }
}
fn single_byte(charset: Charset, byte: u8, mode: Mode, output: &mut String) -> Option<usize> {
    if !byte.is_ascii() {
        replacement(mode, output)?;
        return Some(1_usize);
    }
    let ch = match charset {
        Charset::Roman if byte == 0x5c_u8 => '\u{a5}',
        Charset::Roman if byte == 0x7e_u8 => '\u{203e}',
        Charset::Katakana if (0x21_u8..=0x5f_u8).contains(&byte) => {
            let offset = u32::from(byte.saturating_sub(0x21_u8));
            let katakana = char::from_u32(0xff61_u32.saturating_add(offset))?;
            output.push(katakana);
            return Some(1_usize);
        }
        Charset::Katakana if byte > 0x1f_u8 => {
            replacement(mode, output)?;
            return Some(1_usize);
        }
        Charset::Katakana | Charset::Roman | Charset::Ascii | Charset::Jis0208 | Charset::Other => {
            char::from(byte)
        }
    };
    output.push(ch);
    Some(1_usize)
}
struct Decoder<'a> {
    codec: Codec,
    body: &'a [u8],
    mode: Mode,
    charset: Charset,
    lead: Option<u8>,
    output: String,
    offset: usize,
}
impl<'a> Decoder<'a> {
    fn pair(&mut self, pending: u8, trail: u8) -> Option<()> {
        let printable =
            (0x21_u8..=0x7e_u8).contains(&pending) && (0x21_u8..=0x7e_u8).contains(&trail);
        let decoded = if printable {
            jis0208(pending, trail)
        } else {
            None
        };
        match decoded {
            Some(ch) => self.output.push(ch),
            None => replacement(self.mode, &mut self.output)?,
        }
        Some(())
    }
    fn jis(&mut self, byte: u8) -> Option<()> {
        let consumed = match byte {
            0x00..=0x1f => {
                self.output.push(char::from(byte));
                1_usize
            }
            0x21..=0x7e => {
                self.lead = Some(byte);
                1_usize
            }
            0x20_u8 | 0x7f_u8 => {
                replacement(self.mode, &mut self.output)?;
                let extra =
                    usize::from(self.body.get(self.offset.saturating_add(1_usize)).is_some());
                extra.saturating_add(1_usize)
            }
            _ => {
                replacement(self.mode, &mut self.output)?;
                1_usize
            }
        };
        self.offset = self.offset.checked_add(consumed)?;
        Some(())
    }
    fn escape(&mut self) -> Option<()> {
        let tail = self.body.get(self.offset..).unwrap_or_default();
        let (consumed, target) = escape_text(self.codec, tail, self.mode, &mut self.output)?;
        if let Some(charset) = target {
            self.charset = charset;
        }
        self.offset = self.offset.checked_add(consumed)?;
        Some(())
    }
    fn step(&mut self, byte: u8) -> Option<()> {
        if let Some(pending) = self.lead.take() {
            self.pair(pending, byte)?;
            self.offset = self.offset.checked_add(1_usize)?;
            return Some(());
        }
        if byte == 0x1b_u8 {
            return self.escape();
        }
        if matches!(self.charset, Charset::Jis0208) {
            return self.jis(byte);
        }
        if matches!(self.codec, Codec::Kr) && matches!(byte, 0x0e_u8 | 0x0f_u8) {
            self.offset = self.offset.checked_add(1_usize)?;
            return Some(());
        }
        let consumed = single_byte(self.charset, byte, self.mode, &mut self.output)?;
        self.offset = self.offset.checked_add(consumed)?;
        Some(())
    }
    fn run(&mut self) -> Option<()> {
        while let Some(&byte) = self.body.get(self.offset) {
            self.step(byte)?;
        }
        if self.lead.is_some() {
            replacement(self.mode, &mut self.output)?;
        }
        Some(())
    }
}
pub(super) fn iso_text(body: &[u8], codec_name: &str, mode: Mode) -> Option<String> {
    let mut decoder = Decoder {
        codec: codec_kind(codec_name)?,
        body,
        mode,
        charset: Charset::Ascii,
        lead: None,
        output: String::new(),
        offset: 0_usize,
    };
    decoder.run()?;
    Some(decoder.output)
}
