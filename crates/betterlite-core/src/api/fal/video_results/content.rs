use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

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
    let text = value.to_str().ok()?;
    let mut changed = false;
    let mut parameters = Vec::new();
    for part in text.split(';') {
        let mut parameter = part.to_owned();
        if let Some((name, raw)) = part.split_once('=')
            && name.trim().eq_ignore_ascii_case("charset")
        {
            let trimmed = raw.trim();
            let quoted = trimmed
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'));
            let label = quoted.unwrap_or(trimmed);
            if let Some(alias) = utf16_alias(label.trim()) {
                parameter = if quoted.is_some() {
                    format!("{name}=\"{alias}\"")
                } else {
                    format!("{name}={alias}")
                };
                changed = true;
            }
        }
        parameters.push(parameter);
    }
    if !changed {
        return None;
    }
    HeaderValue::from_str(&parameters.join(";")).ok()
}

fn utf16_alias(label: &str) -> Option<&'static str> {
    let normalized = label.to_ascii_lowercase();
    let parts: Vec<&str> = normalized
        .split(['-', '_', ' '])
        .filter(|part| !part.is_empty())
        .collect();
    match parts.as_slice() {
        ["utf", "16", "le"] => Some("utf-16le"),
        ["utf", "16", "be"] => Some("utf-16be"),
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
