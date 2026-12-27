use serde_json::Value;

mod tests;

#[must_use]
pub fn archive_body(content_type: &str, bytes: &[u8]) -> Option<Value> {
    let media_type = content_type.split(';').next()?.trim_ascii();
    media_type
        .eq_ignore_ascii_case("application/zip")
        .then(|| Value::from(bytes))
}
