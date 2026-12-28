use betterlite_http::proxy::limits::body_text::{
    DecodeError, body_text, decode_value, header_encoding,
};
use betterlite_http::proxy::outbound::text_headers;
use http::header::{CONTENT_TYPE, HeaderMap};
use std::collections::{BTreeMap, btree_map::Entry};
use url::Url;

use crate::api::fal::video_prepare::VideoHeaders;
use crate::api::fal::video_prepare::decode::{FalVideoReply, decode_fal_video_reply};
use crate::api::fal::video_prepare::error::get_error_class;
use crate::api::media_providers::fal_artifact_text::{
    FatalCodecError, decode_artifact, parameter, resolve_codec,
};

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
        let text = artifact_text(&response.headers, &response.body)
            .map_err(VideoResultsError::ArtifactDecode)?;
        return Err(VideoResultsError::ArtifactStatus {
            status: response.status,
            headers: joined_headers(&response.headers),
            text,
        });
    }
    Ok(response.body)
}

struct Continuation(Option<u32>, String, bool);
fn artifact_text(headers: &HeaderMap, body: &[u8]) -> Result<String, DecodeError> {
    if body.is_empty() {
        return Ok(String::new());
    }
    let encoding = header_encoding(headers);
    let values: Vec<_> = headers
        .get_all(CONTENT_TYPE)
        .iter()
        .map(|value| decode_value(value.as_bytes(), encoding))
        .collect();
    if values.is_empty() {
        return body_text(&HeaderMap::new(), body);
    }
    let Some(charset) = content_type_charset(&values.join(", "))? else {
        return body_text(&HeaderMap::new(), body);
    };
    decode_artifact(&charset, body)
}
fn content_type_charset(content_type: &str) -> Result<Option<String>, DecodeError> {
    let mut rest = Some(content_type);
    let mut first = true;
    let mut chunks: Vec<Continuation> = Vec::new();
    while let Some(remaining) = rest {
        let (segment, tail) = segment_and_tail(remaining);
        rest = tail;
        let (raw_name, raw_value) = segment.split_once('=').unwrap_or((segment, ""));
        let name = raw_name.trim();
        let value = unquote_parameter(raw_value.trim());
        if name.eq_ignore_ascii_case("charset") {
            return Ok(value.is_ascii().then(|| value.to_ascii_lowercase()));
        }
        if !first && let Some((number, encoded)) = parse_continuation(name) {
            chunks.push(Continuation(number, value, encoded));
        }
        first = false;
    }
    if chunks.is_empty() {
        return Ok(None);
    }
    group_charset(chunks)
}
fn parse_continuation(name: &str) -> Option<(Option<u32>, bool)> {
    if !name.get(..7)?.eq_ignore_ascii_case("charset") {
        return None;
    }
    let tail = name.get(7..)?.strip_prefix('*')?;
    let encoded = name.ends_with('*');
    if tail.is_empty() {
        return Some((None, encoded));
    }
    let digits = tail.strip_suffix('*').unwrap_or(tail);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((Some(digits.parse::<u32>().ok()?), encoded))
}
fn segment_and_tail(rest: &str) -> (&str, Option<&str>) {
    let end = rest.match_indices(';').find_map(|(index, _)| {
        let prefix = rest.get(..index)?;
        let quotes = prefix.matches('"').count();
        let escaped = prefix.matches("\\\"").count();
        ((quotes & 1_usize) == (escaped & 1_usize)).then_some(index)
    });
    let Some((head, tail)) = end.and_then(|position| rest.split_at_checked(position)) else {
        return (rest, None);
    };
    (head, tail.strip_prefix(';'))
}
fn unquote_parameter(raw: &str) -> String {
    if let Some(quoted) = raw
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
    {
        return quoted.replace("\\\\", "\\").replace("\\\"", "\"");
    }
    if let Some(angle) = raw
        .strip_prefix('<')
        .and_then(|text| text.strip_suffix('>'))
    {
        return angle.to_owned();
    }
    raw.to_owned()
}
fn unquote_extended(value: &str) -> String {
    let mut result = String::new();
    let mut chars = value.chars();
    let hex = |ch: char| -> Option<u8> {
        let digit = ch.to_digit(16)?;
        u8::try_from(digit).ok()
    };
    while let Some(ch) = chars.next() {
        if ch != '%' {
            result.push(ch);
            continue;
        }
        let mut lookahead = chars.clone();
        let high = lookahead.next().and_then(hex);
        let low = lookahead.next().and_then(hex);
        if let (Some(high_digit), Some(low_digit)) = (high, low) {
            result.push(char::from(
                high_digit.wrapping_shl(4_u32).wrapping_add(low_digit),
            ));
            chars = lookahead;
        } else {
            result.push('%');
        }
    }
    result
}
fn group_charset(mut entries: Vec<Continuation>) -> Result<Option<String>, DecodeError> {
    if entries.iter().any(|entry| entry.0 == Some(0)) {
        entries.retain(|entry| entry.0.is_some());
    }
    entries.sort_by_key(|entry| entry.0.unwrap_or(0));
    let extended = entries.iter().any(|entry| entry.2);
    let mut joined = String::new();
    for entry in entries {
        let piece = if entry.2 {
            unquote_extended(&entry.1)
        } else {
            entry.1
        };
        joined.push_str(&piece);
    }
    let plain = joined.is_ascii().then(|| joined.to_ascii_lowercase());
    if !extended {
        return Ok(plain);
    }
    let mut parts = joined.splitn(3, '\'');
    let first = parts.next().unwrap_or_default();
    let Some(body) = parts.nth(1) else {
        return Ok(plain);
    };
    let pcharset = if first.is_empty() { "us-ascii" } else { first };
    let decoded = match resolve_codec(pcharset) {
        Some(module) => match parameter::decode(module, &raw_unicode_bytes(body)) {
            Ok(Some(text)) => text,
            Ok(None) => body.to_owned(),
            Err(FatalCodecError) => return Err(DecodeError::MissingUtf32Bom),
        },
        None => body.to_owned(),
    };
    Ok(decoded.is_ascii().then(|| decoded.to_ascii_lowercase()))
}
fn raw_unicode_bytes(text: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for ch in text.chars() {
        let code = u32::from(ch);
        let piece = u8::try_from(code)
            .map_or_else(|_| format!("\\U{code:08x}").into_bytes(), |byte| vec![byte]);
        bytes.extend(piece);
    }
    bytes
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
