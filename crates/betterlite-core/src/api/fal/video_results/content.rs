use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::str::from_utf8;

use betterlite_http::proxy::limits::body_text::body_text;
use betterlite_http::proxy::outbound::text_headers;
use http::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use url::Url;

use crate::api::fal::video_prepare::VideoHeaders;
use crate::api::fal::video_prepare::decode::{FalVideoReply, decode_fal_video_reply};
use crate::api::fal::video_prepare::error::get_error_class;

use super::UpstreamReply;
use super::error::VideoResultsError;
use super::text::{error_text, result_error};
use super::transport::{VideoClients, VideoTransport};
use betterlite_http::client_kind::ClientKind;

pub async fn content_response<T>(
    clients: &VideoClients<'_, T>,
    kind: ClientKind,
    reply: &UpstreamReply,
) -> Result<Vec<u8>, VideoResultsError>
where
    T: VideoTransport + Sync,
{
    if let Some(message) = result_error(reply.status, &reply.body) {
        return Err(VideoResultsError::Upstream(get_error_class(
            &message,
            reply.status,
            &reply.headers,
        )));
    }
    let decoded = decode_fal_video_reply(reply.status, &reply.headers, &reply.body)?;
    let url = extract_video_url(&decoded)?;
    let artifact = Url::parse(&url).map_err(VideoResultsError::ArtifactUrl)?;
    // LiteLLM fetches the provider-produced artifact from a freshly built client and forwards none of the queue credentials
    let response = clients
        .for_kind(kind)
        .get(artifact, HeaderMap::new())
        .await
        .map_err(VideoResultsError::ArtifactTransport)?;
    if !(200..=299).contains(&response.status) {
        let headers = artifact_headers(&response.headers);
        let text =
            body_text(&headers, &response.body).map_err(VideoResultsError::ArtifactDecode)?;
        return Err(VideoResultsError::ArtifactStatus {
            status: response.status,
            headers: joined_headers(&response.headers),
            text,
        });
    }
    Ok(response.body)
}

// httpx resolves the declared charset through Python's codec registry, which accepts separated UTF-16 endian labels.
fn artifact_headers(headers: &HeaderMap) -> HeaderMap {
    let mut normalized = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        if name == CONTENT_TYPE
            && let Some(replacement) = normalized_content_type(value)
        {
            normalized.append(name.clone(), replacement);
            continue;
        }
        normalized.append(name.clone(), value.clone());
    }
    normalized
}

fn normalized_content_type(value: &HeaderValue) -> Option<HeaderValue> {
    let mut changed = false;
    let mut rebuilt = Vec::with_capacity(value.len());
    let mut segment = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    for &byte in value.as_bytes() {
        if escaped {
            segment.push(byte);
            escaped = false;
            continue;
        }
        if byte == b'\\' && quoted {
            segment.push(byte);
            escaped = true;
            continue;
        }
        if byte == b'"' {
            quoted = !quoted;
            segment.push(byte);
            continue;
        }
        if byte == b';' && !quoted {
            changed |= append_segment(&mut rebuilt, &segment);
            rebuilt.push(b';');
            segment.clear();
            continue;
        }
        segment.push(byte);
    }
    changed |= append_segment(&mut rebuilt, &segment);
    if !changed {
        return None;
    }
    HeaderValue::from_bytes(&rebuilt).ok()
}

fn append_segment(rebuilt: &mut Vec<u8>, segment: &[u8]) -> bool {
    let Some(normalized) = normalized_parameter(segment) else {
        rebuilt.extend_from_slice(segment);
        return false;
    };
    rebuilt.extend_from_slice(&normalized);
    true
}

fn normalized_parameter(part: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = part.iter().copied();
    let mut name = Vec::new();
    let mut has_equals = false;
    for byte in bytes.by_ref() {
        if byte == b'=' {
            has_equals = true;
            break;
        }
        name.push(byte);
    }
    if !has_equals {
        return None;
    }
    if !name.trim_ascii().eq_ignore_ascii_case(b"charset") {
        return None;
    }
    let raw: Vec<u8> = bytes.collect();
    let trimmed = raw.trim_ascii();
    let enclosed = trimmed
        .strip_prefix(b"\"")
        .and_then(|rest| rest.strip_suffix(b"\""));
    let quoted = enclosed.is_some();
    let label = enclosed.unwrap_or(trimmed);
    let label_bytes = label.trim_ascii();
    if !label_bytes.is_ascii() {
        return None;
    }
    let alias = utf16_alias(from_utf8(label_bytes).ok()?)?;
    let mut normalized = Vec::with_capacity(part.len());
    normalized.extend_from_slice(&name);
    normalized.push(b'=');
    if quoted {
        normalized.push(b'"');
    }
    normalized.extend_from_slice(alias.as_bytes());
    if quoted {
        normalized.push(b'"');
    }
    Some(normalized)
}

fn utf16_alias(label: &str) -> Option<&'static str> {
    let normalized = label.to_ascii_lowercase();
    let parts: Vec<&str> = normalized
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '.')
        .filter(|part| !part.is_empty())
        .collect();
    match parts.as_slice() {
        ["utf", "16", "le"] | ["utf", "16le"] | ["utf.16le"] => Some("utf-16le"),
        ["utf", "16", "be"] | ["utf", "16be"] | ["utf.16be"] => Some("utf-16be"),
        _ => None,
    }
}

#[must_use]
pub fn joined_headers(headers: &HeaderMap) -> VideoHeaders {
    let mut joined = BTreeMap::new();
    for (name, value) in text_headers::<Vec<(String, String)>>(headers) {
        match joined.entry(name) {
            Entry::Vacant(slot) => {
                slot.insert(value);
            }
            Entry::Occupied(mut slot) => {
                let current = slot.get_mut();
                current.push_str(", ");
                current.push_str(&value);
            }
        }
    }
    joined
}

pub fn extract_video_url(reply: &FalVideoReply) -> Result<String, VideoResultsError> {
    if let Some(url) = reply.video.as_ref().and_then(|video| video.url.as_deref()) {
        return Ok(url.to_owned());
    }
    error_text(reply)
        .filter(|text| !text.is_empty())
        .map_or_else(
            || Err(VideoResultsError::MissingVideoUrl),
            |detail| Err(VideoResultsError::MissingVideoUrlDetail { detail }),
        )
}
