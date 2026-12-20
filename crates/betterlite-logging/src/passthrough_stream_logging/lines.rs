use betterlite_models::utf8_text::decode_replacing_invalid;

#[must_use]
pub fn convert_raw_bytes_to_str_lines(raw_bytes: &[Vec<u8>]) -> Vec<String> {
    let text = decode_replacing_invalid(&raw_bytes.concat());
    text.split('\n')
        // str.strip follows str.isspace, which accepts U+001C to U+001F where Rust's trim does not.
        .map(|line| {
            line.trim_matches(|character: char| {
                matches!(character, '\u{1c}'..='\u{1f}') || character.is_whitespace()
            })
        })
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}
