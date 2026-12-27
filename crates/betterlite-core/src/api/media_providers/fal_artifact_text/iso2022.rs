use super::codecs::Mode;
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
enum Escape {
    Valid(usize),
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
#[derive(Clone, Copy)]
enum Designation {
    Paren,
    Dollar,
}
const fn final_allowed(codec: Codec, designation: Designation, final_byte: u8) -> bool {
    match (codec, designation) {
        (Codec::Jp | Codec::Jp1, Designation::Paren) => matches!(final_byte, b'B' | b'J'),
        (Codec::Jp2, Designation::Paren) => matches!(final_byte, b'A' | b'B' | b'F' | b'J'),
        (Codec::Jp3 | Codec::Jp2004 | Codec::Kr, Designation::Paren) => {
            matches!(final_byte, b'B')
        }
        (Codec::JpExt, Designation::Paren) => matches!(final_byte, b'B' | b'I' | b'J'),
        (Codec::Jp, Designation::Dollar) => matches!(final_byte, b'@' | b'B'),
        (Codec::Jp1 | Codec::JpExt, Designation::Dollar) => {
            matches!(final_byte, b'@' | b'B' | b'D')
        }
        (Codec::Jp2, Designation::Dollar) => {
            matches!(final_byte, b'@' | b'A' | b'B' | b'C' | b'D')
        }
        (Codec::Jp3, Designation::Dollar) => matches!(final_byte, b'B' | b'O' | b'P'),
        (Codec::Jp2004, Designation::Dollar) => matches!(final_byte, b'B' | b'P' | b'Q'),
        (Codec::Kr, Designation::Dollar) => matches!(final_byte, b'C'),
    }
}
const fn escape_result(allowed: bool, length: usize) -> Escape {
    if allowed {
        Escape::Valid(length)
    } else {
        Escape::Invalid(length)
    }
}
const fn escape_sequence(codec: Codec, tail: &[u8]) -> Escape {
    match tail {
        [0x1b_u8] => Escape::Invalid(1_usize),
        [0x1b_u8, b'(', final_byte, ..] | [0x1b_u8, b')', final_byte, ..] => escape_result(
            final_allowed(codec, Designation::Paren, *final_byte),
            3_usize,
        ),
        [0x1b_u8, b'.', final_byte, ..] => escape_result(
            matches!(codec, Codec::Jp2) && matches!(*final_byte, b'A' | b'B' | b'F' | b'J'),
            3_usize,
        ),
        [0x1b_u8, b'$', b'(', final_byte, ..] | [0x1b_u8, b'$', b')', final_byte, ..] => {
            escape_result(
                final_allowed(codec, Designation::Dollar, *final_byte),
                4_usize,
            )
        }
        [0x1b_u8, b'$', b'(' | b')', ..] => Escape::Invalid(3_usize),
        [0x1b_u8, b'$', final_byte, ..] => escape_result(
            final_allowed(codec, Designation::Dollar, *final_byte),
            3_usize,
        ),
        [0x1b_u8, b'(', ..] | [0x1b_u8, b')', ..] | [0x1b_u8, b'.', ..] | [0x1b_u8, b'$', ..] => {
            Escape::Invalid(tail.len())
        }
        [0x1b_u8, b'N', ..] if matches!(codec, Codec::Jp2) => {
            escape_result(tail.len() > 2_usize, 2_usize)
        }
        _ => Escape::Literal,
    }
}
fn escape_text(codec: Codec, tail: &[u8], mode: Mode, output: &mut String) -> Option<usize> {
    let span = match escape_sequence(codec, tail) {
        Escape::Valid(span) => span,
        Escape::Invalid(span) => match mode {
            Mode::Replace => {
                output.push(char::REPLACEMENT_CHARACTER);
                span
            }
            Mode::Strict => return None,
        },
        Escape::Literal => {
            output.push(char::from(0x1b_u8));
            1_usize
        }
    };
    Some(span)
}
pub(super) fn iso_text(body: &[u8], codec_name: &str, mode: Mode) -> Option<String> {
    let codec = codec_kind(codec_name)?;
    let (mut output, mut offset) = (String::new(), 0_usize);
    while let Some(&byte) = body.get(offset) {
        let consumed = match byte {
            0x1b_u8 => {
                let tail = body.get(offset..).unwrap_or_default();
                escape_text(codec, tail, mode, &mut output)?
            }
            0x0e_u8 | 0x0f_u8 if matches!(codec, Codec::Kr) => 1_usize,
            0x00..=0x7f => {
                output.push(char::from(byte));
                1_usize
            }
            _ => match mode {
                Mode::Replace => {
                    output.push(char::REPLACEMENT_CHARACTER);
                    1_usize
                }
                Mode::Strict => return None,
            },
        };
        offset = offset.checked_add(consumed)?;
    }
    Some(output)
}
