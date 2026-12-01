use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

use crate::auth_headers::credential::CredentialError;

// Python's b64decode ignores trailing bits and demands canonical padding for a partial group
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

// The langfuse parser: strip every Basic marker plus surrounding whitespace, base64-decode as text, take the part
// before the first colon. A str that is not ASCII fails before the bytes are decoded, as Python's b64decode does.
pub fn langfuse_public_key(credential: &str) -> Result<String, CredentialError> {
    let replaced = credential.replace("Basic ", "");
    let stripped = replaced.trim_matches(is_strip_whitespace);
    if !stripped.is_ascii() {
        return Err(CredentialError::NonAscii);
    }
    let decoded = decode_python_base64(stripped.as_bytes())?;
    let text = str::from_utf8(&decoded).map_err(|_error| CredentialError::Utf8)?;
    Ok(text.split(':').next().unwrap_or_default().to_owned())
}

// cpython's binascii.a2b_base64 without validate=True: bytes outside the alphabet are transparent, padding counts
// only after the last alphabet byte, and a remainder of one data byte is the count error rather than padding.
fn decode_python_base64(raw: &[u8]) -> Result<Vec<u8>, CredentialError> {
    let is_symbol = |byte: &u8| {
        matches!(
            *byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/'
        )
    };
    let trailing_padding = raw.iter().rposition(is_symbol).map_or(0_usize, |index| {
        raw.get(index..)
            .unwrap_or_default()
            .iter()
            .filter(|byte| **byte == b'=')
            .count()
    });
    let mut symbols: Vec<u8> = raw.iter().copied().filter(is_symbol).collect();
    match symbols.len() & 3_usize {
        0_usize => {}
        2_usize if trailing_padding < 2_usize => return Err(CredentialError::Base64Padding),
        3_usize if trailing_padding < 1_usize => return Err(CredentialError::Base64Padding),
        1_usize => return Err(CredentialError::Base64Count(symbols.len())),
        2_usize | 3_usize => {}
        _ => {}
    }
    while !symbols.len().is_multiple_of(4_usize) {
        symbols.push(b'=');
    }
    BASE64
        .decode(&symbols)
        .map_err(|_error| CredentialError::Base64Padding)
}

// str.strip() and str.isspace() also count U+001C to U+001F, which char::is_whitespace leaves out
const fn is_strip_whitespace(letter: char) -> bool {
    match letter {
        '\u{1c}'..='\u{1f}' => true,
        _ => letter.is_whitespace(),
    }
}
