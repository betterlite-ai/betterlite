use super::FatalCodecError;
use super::codecs::Mode;
use super::tables::{GB2312, bmp, pair_index};

// The decoder checks membership independently of the destination register.
const DESIGNATIONS: &[(&str, &[u8], &[u8])] = &[
    ("iso2022_jp", b"BJ", b"@B"),
    ("iso2022_jp_1", b"BJ", b"@BD"),
    ("iso2022_jp_2", b"ABFJ", b"@ABCD"),
    ("iso2022_jp_3", b"B", b"BOP"),
    ("iso2022_jp_2004", b"B", b"BPQ"),
    ("iso2022_jp_ext", b"BIJ", b"@BD"),
    ("iso2022_kr", b"B", b"C"),
];
const JIS0208: &[u8] = include_bytes!("../fixtures/jis0208.bin");
const JIS0212: &[u8] = include_bytes!("../fixtures/jis0212.bin");
const KSX1001: &[u8] = include_bytes!("../fixtures/ksx1001.bin");
const PLANE_ONE: &[u8] = include_bytes!("../fixtures/jis0213-1.bin");
const PLANE_TWO: &[u8] = include_bytes!("../fixtures/jis0213-2.bin");
// Plane one gained ten assignments in 2004.
const ADDED_2004: &[u32] = &[
    0x4ff1, 0x525d, 0x2_0b9f, 0x541e, 0x5653, 0x59f8, 0x5c5b, 0x5e77, 0x7626, 0x7e6b,
];
const GREEK: &[u8] = include_bytes!("../fixtures/jp2-greek.bin");

#[derive(Clone, Copy)]
enum Charset {
    Single(u8),
    Double(u8),
}

struct Decoder<'name> {
    name: &'name str,
    single: &'static [u8],
    double: &'static [u8],
    g0: Charset,
    g1: Charset,
    g2: u8,
    shifted: bool,
    mode: Mode,
    fatal: bool,
    output: String,
}

pub(super) fn iso_text(
    mut body: &[u8],
    name: &str,
    mode: Mode,
) -> Result<Option<String>, FatalCodecError> {
    let Some(&(_, single, double)) = DESIGNATIONS.iter().find(|entry| entry.0 == name) else {
        return Ok(None);
    };
    let mut decoder = Decoder {
        name,
        single,
        double,
        g0: Charset::Single(b'B'),
        g1: Charset::Single(b'B'),
        g2: b'B',
        shifted: false,
        mode,
        fatal: false,
        output: String::new(),
    };
    while let Some(&byte) = body.first() {
        let Some(used) = decoder.step(byte, body) else {
            return if decoder.fatal {
                Err(FatalCodecError)
            } else {
                Ok(None)
            };
        };
        let Some(rest) = body.get(used..) else {
            return Ok(None);
        };
        body = rest;
    }
    Ok(Some(decoder.output))
}

impl Decoder<'_> {
    fn step(&mut self, byte: u8, body: &[u8]) -> Option<usize> {
        if byte == 0x1b {
            return self.escape(body);
        }
        if self.name == "iso2022_kr" && matches!(byte, 0x0e | 0x0f) {
            self.shifted = byte == 0x0e_u8;
            return Some(1_usize);
        }
        match byte {
            b'\n' => {
                self.shifted = false;
                self.output.push('\n');
            }
            0x20..=0x7f => return self.graphic(byte, body),
            0x80..=0xff => self.output.push(self.mode.invalid()?),
            _ => self.output.push(char::from(byte)),
        }
        Some(1_usize)
    }

    fn graphic(&mut self, byte: u8, body: &[u8]) -> Option<usize> {
        let register = if self.shifted { self.g1 } else { self.g0 };
        match register {
            Charset::Single(mark) => self.draw_single(mark, byte),
            Charset::Double(mark) => self.draw_pair(mark, byte, body),
        }
    }

    fn draw_single(&mut self, mark: u8, byte: u8) -> Option<usize> {
        let ch = single_char(mark, byte).or_else(|| self.mode.invalid())?;
        self.output.push(ch);
        Some(1_usize)
    }

    fn draw_pair(&mut self, mark: u8, byte: u8, body: &[u8]) -> Option<usize> {
        let pair = body
            .get(1_usize)
            .copied()
            .and_then(|trail| pair_chars(mark, byte, trail));
        if let Some((first, second)) = pair {
            self.output.push(first);
            self.output.extend(second);
        } else {
            self.output.push(self.mode.invalid()?);
        }
        Some(body.len().min(2_usize))
    }

    fn escape(&mut self, body: &[u8]) -> Option<usize> {
        match body {
            [_, b'(' | b')' | b'$' | b'.' | b'&', ..] => {
                let length = escape_length(body, self.name != "iso2022_kr")?;
                if !self.designate(body.get(1..length)?) {
                    self.output.push(self.mode.invalid()?);
                }
                Some(length)
            }
            [_, b'N', byte, ..] if self.name == "iso2022_jp_2" => {
                let ch = match self.g2 {
                    b'A' if byte.is_ascii() => Some(char::from(*byte | 0x80_u8)),
                    b'B' if byte.is_ascii() => Some(char::from(*byte)),
                    b'F' if byte.is_ascii() => bmp(GREEK, usize::from(*byte)),
                    b'F' => Some(char::from(*byte ^ 0x80_u8)),
                    b'J' => {
                        self.fatal = true;
                        return None;
                    }
                    _ => None,
                };
                self.output.push(ch.or_else(|| self.mode.invalid())?);
                Some(3_usize)
            }
            [_] | [_, b'N'] if body.len() == 1_usize || self.name == "iso2022_jp_2" => {
                self.output.push(self.mode.invalid()?);
                Some(body.len())
            }
            _ => {
                let length = body
                    .iter()
                    .position(|&byte| matches!(byte, b'@'..=b'Z'))
                    .map_or(body.len(), |index| index.saturating_add(1_usize));
                self.output
                    .extend(body.get(..length)?.iter().copied().map(char::from));
                Some(length)
            }
        }
    }

    fn designate(&mut self, sequence: &[u8]) -> bool {
        let Some((&mark, prefix)) = sequence.split_last() else {
            return false;
        };
        if prefix == b"(" && self.single.contains(&mark) {
            self.g0 = Charset::Single(mark);
            return true;
        }
        if prefix == b")" && self.single.contains(&mark) {
            self.g1 = Charset::Single(mark);
            return true;
        }
        if prefix == b"." && self.name == "iso2022_jp_2" && self.single.contains(&mark) {
            self.g2 = mark;
            return true;
        }
        if self.double.contains(&mark) {
            if prefix == b"$" || prefix == b"$(" {
                self.g0 = Charset::Double(mark);
                return true;
            }
            if prefix == b"$)" {
                self.g1 = Charset::Double(mark);
                return true;
            }
        }
        if mark == b'B'
            && prefix.get(2_usize) == Some(&0x1b_u8)
            && prefix.get(3_usize) == Some(&b'$')
            && prefix.len() == 4_usize
            && self.name != "iso2022_kr"
        {
            self.g0 = Charset::Double(b'B');
            return true;
        }
        false
    }
}

fn escape_length(body: &[u8], revisions: bool) -> Option<usize> {
    let mut index = 1_usize;
    while index < 16_usize {
        let Some(&byte) = body.get(index) else {
            // HTTPX's incremental decoder can hold only eight pending bytes until flush.
            return (body.len() <= 8_usize).then_some(body.len());
        };
        index = index.saturating_add(1_usize);
        if matches!(byte, b'@'..=b'Z') {
            return Some(index);
        }
        if revisions && byte == b'&' && body.get(index) == Some(&b'@') {
            index = index.saturating_add(2_usize);
        }
    }
    Some(1_usize)
}

fn single_char(mark: u8, byte: u8) -> Option<char> {
    match (mark, byte) {
        (b'J', b'\\') => Some('\u{a5}'),
        (b'J', b'~') => Some('\u{203e}'),
        (b'B' | b'J', _) => Some(char::from(byte)),
        (b'I', 0x21..=0x5f) => char::from_u32(0xff40_u32.checked_add(u32::from(byte))?),
        _ => None,
    }
}

fn pair_chars(mark: u8, lead: u8, trail: u8) -> Option<(char, Option<char>)> {
    let index = pair_index(lead, trail)?;
    let table = match mark {
        b'@' | b'B' => JIS0208,
        b'A' => GB2312,
        b'C' => KSX1001,
        b'D' => JIS0212,
        b'O'..=b'Q' => return jis0213(mark, index),
        _ => return None,
    };
    Some((bmp(table, index)?, None))
}

fn jis0213(mark: u8, index: usize) -> Option<(char, Option<char>)> {
    let plane = if mark == b'P' { PLANE_TWO } else { PLANE_ONE };
    let bytes = plane.get(index.checked_mul(4_usize)?..)?.first_chunk()?;
    let code = u32::from_le_bytes(*bytes);
    if mark == b'O' && ADDED_2004.contains(&code) {
        return None;
    }
    // Entries above Unicode's range pack two BMP characters in display order.
    match code {
        0 => None,
        1..=0x10_ffff => Some((char::from_u32(code)?, None)),
        _ => Some((
            char::from_u32(code >> 16_u32)?,
            Some(char::from_u32(code & 0xffff_u32)?),
        )),
    }
}
