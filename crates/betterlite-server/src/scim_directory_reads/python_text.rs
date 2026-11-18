// Python's str whitespace also has the four ASCII separators Rust leaves out of char::is_whitespace
pub fn is_space(character: char) -> bool {
    let separators = '\u{1c}'..='\u{1f}';
    character.is_whitespace() || separators.contains(&character)
}
