use super::codecs::Mode;
use super::tables::{GB2312, bmp, pair_index};

#[derive(Clone, Copy)]
pub(super) enum State {
    Gb2312,
    Ascii,
    Shifted,
}

pub(super) fn decode(mut body: &[u8], mut state: State, mode: Mode) -> Option<String> {
    let mut text = String::new();
    while let Some((&byte, rest)) = body.split_first() {
        body = rest;
        match (state, byte, rest) {
            (State::Ascii, b'~', [escape @ (b'~' | b'{' | b'\n'), after @ ..]) => {
                if *escape == b'~' {
                    text.push('~');
                } else if *escape == b'{' {
                    state = State::Shifted;
                } else {
                    // tilde-newline is a line continuation and is dropped
                }
                body = after;
            }
            (State::Shifted, b'~', [b'}', after @ ..]) => {
                state = State::Ascii;
                body = after;
            }
            (State::Ascii, b'~' | 0x80..=0xff, _) => text.push(mode.invalid()?),
            (State::Ascii | State::Gb2312, 0..=0x7f, _) => text.push(char::from(byte)),
            (State::Gb2312 | State::Shifted, _, _) => {
                let mask = if matches!(state, State::Gb2312) {
                    0x80_u8
                } else {
                    0_u8
                };
                let pair = rest
                    .first()
                    .and_then(|trail| pair_index(byte ^ mask, *trail ^ mask));
                if let Some(ch) = pair.and_then(|index| bmp(GB2312, index)) {
                    text.push(ch);
                    body = rest.get(1..)?;
                } else {
                    text.push(mode.invalid()?);
                }
            }
        }
    }
    Some(text)
}
