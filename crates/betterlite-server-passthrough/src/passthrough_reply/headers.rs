const DROPPED_HEADERS: [&str; 10] = [
    "transfer-encoding",
    "content-encoding",
    "set-cookie",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "upgrade",
];

// _merge_passthrough_streaming_headers: the upstream headers as httpx's dict view reads them minus the hop and cookie headers, then the custom headers laid over them
#[must_use]
pub fn merge_stream_headers(
    upstream: Option<&[(String, String)]>,
    custom: &[(String, String)],
) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = Vec::new();
    for (name, value) in upstream.unwrap_or_default() {
        let lowered = name.to_ascii_lowercase();
        if DROPPED_HEADERS.contains(&lowered.as_str()) {
            continue;
        }
        // httpx lowercases each name and joins a repeated one's values with ", "
        match merged.iter_mut().find(|(seen, _)| *seen == lowered) {
            Some((_, joined)) => {
                joined.push_str(", ");
                joined.push_str(value);
            }
            None => merged.push((lowered, value.clone())),
        }
    }
    for (name, value) in custom {
        // a dict update matches names case-sensitively and keeps the first position
        match merged.iter_mut().find(|(seen, _)| seen == name) {
            Some((_, kept)) => kept.clone_from(value),
            None => merged.push((name.clone(), value.clone())),
        }
    }
    merged
}
