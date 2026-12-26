use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use betterlite_http::proxy::limits::body_text::{DecodeError, body_text};
use betterlite_http::proxy::outbound::text_headers;
use betterlite_models::utf8_text::decode_replacing_invalid;
use http::header::HeaderMap;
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
        let text = match body_text(&response.headers, &response.body) {
            Ok(text) => text,
            Err(DecodeError::MissingUtf32Bom) => decode_replacing_invalid(&response.body),
        };
        return Err(VideoResultsError::ArtifactStatus {
            status: response.status,
            headers: joined_headers(&response.headers),
            text,
        });
    }
    Ok(response.body)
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
