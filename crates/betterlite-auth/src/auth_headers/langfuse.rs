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

// The langfuse parser: strip Basic markers and whitespace, decode as text, take the part before the first colon; a non-ASCII str fails first.
pub fn langfuse_public_key(credential: &str) -> Result<String, CredentialError> {
    let replaced = credential.replace("Basic ", "");
    let stripped = replaced.trim_matches(|letter: char| {
        letter.is_whitespace() || matches!(letter, '\u{1c}'..='\u{1f}')
    });
    if !stripped.is_ascii() {
        return Err(CredentialError::NonAscii);
    }
    let decoded = decode_loose_base64(stripped.as_bytes())?;
    let text = str::from_utf8(&decoded).map_err(|_error| CredentialError::Utf8)?;
    Ok(text.split(':').next().unwrap_or_default().to_owned())
}

// cpython's binascii.a2b_base64 without validate=True: bytes outside the alphabet are transparent, padding counts only after the last alphabet byte.
fn decode_loose_base64(raw: &[u8]) -> Result<Vec<u8>, CredentialError> {
    let is_symbol = |byte: &u8| {
        matches!(
            *byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/'
        )
    };
    let mut trailing_padding = 0_usize;
    if let Some(index) = raw.iter().rposition(is_symbol) {
        for byte in raw.get(index..).unwrap_or_default() {
            if *byte == b'=' {
                trailing_padding = trailing_padding.saturating_add(1_usize);
            }
        }
    }
    let mut symbols: Vec<u8> = raw.iter().copied().filter(is_symbol).collect();
    let remainder = symbols.len() & 3_usize;
    if remainder == 1_usize {
        return Err(CredentialError::Base64Count(symbols.len()));
    }
    let short_padding = (remainder == 2_usize && trailing_padding < 2_usize)
        || (remainder == 3_usize && trailing_padding < 1_usize);
    if short_padding {
        return Err(CredentialError::Base64Padding);
    }
    symbols.resize(symbols.len().next_multiple_of(4_usize), b'=');
    BASE64
        .decode(&symbols)
        .map_err(|_error| CredentialError::Base64Padding)
}
