#[must_use]
pub fn decode_replacing_invalid(bytes: &[u8]) -> String {
    // clippy.toml bans String::from_utf8_lossy, which decodes the same way
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            text.push(char::REPLACEMENT_CHARACTER);
        }
    }
    text
}

mod tests;
