use http::{HeaderMap, HeaderValue, header};

const REMOVED: [char; 4] = ['"', '\\', '\r', '\n'];
const FALLBACK: &str = "download";
const NOSNIFF: &str = "nosniff";

// _sanitize_header_filename: strip the four characters, trim Python's whitespace, and name the download when nothing is left
pub(super) fn sanitize_header_filename(filename: &str) -> String {
    let stripped: String = filename
        .chars()
        .filter(|character| !REMOVED.contains(character))
        .collect();
    // Python's str.strip() also drops the information separators Rust does not call whitespace
    let trimmed = stripped.trim_matches(|character: char| {
        character.is_whitespace() || matches!(character, '\u{1c}'..='\u{1f}')
    });
    if trimmed.is_empty() {
        String::from(FALLBACK)
    } else {
        trimmed.to_owned()
    }
}

// safe_download_headers: the attachment name comes from the id as it arrived, and sniffing is off
pub(super) fn safe_download_headers(filename: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let disposition = format!(
        "attachment; filename=\"{}\"",
        sanitize_header_filename(filename)
    );
    if let Ok(value) = HeaderValue::from_bytes(disposition.as_bytes()) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert("x-content-type-options", HeaderValue::from_static(NOSNIFF));
    headers
}
