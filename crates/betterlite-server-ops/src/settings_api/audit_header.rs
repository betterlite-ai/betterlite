use axum::http::HeaderMap;

// Starlette decodes header bytes as latin-1, so every byte becomes one character.
pub(crate) fn changed_by_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("litellm-changed-by")
        .map(|value| value.as_bytes().iter().copied().map(char::from).collect())
}
