const STRIPPED: [char; 4] = ['.', '-', ')', ' '];

// LiteLLM strips whitespace, then bullets and numbering punctuation, then whitespace again
#[must_use]
pub fn clean_competitor_line(line: &str) -> Option<String> {
    let name = line
        .trim()
        .trim_matches(|character| STRIPPED.contains(&character))
        .trim();
    (name.chars().count() > 1).then(|| name.to_owned())
}
