use axum::body::{Body, Bytes};
use axum::http::HeaderMap;
use axum::http::header::CONTENT_LENGTH;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::PassthroughRelay;
use betterlite_core::passthrough_stream::error::PassthroughStreamError;
use betterlite_server_guardrails::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use super::buffered::{buffered_reply, rewritten_body};
use super::dispatch::{event_stream_media, stream_rewritable};
use super::error::ReplyError;
use super::headers::merge_stream_headers;
use super::hooks::{ReplyHooks, ReplyScope, UpstreamView};
use super::parts::{header_map, header_pairs, reply};

pub type ChunkStream = BoxStream<'static, Result<Bytes, PassthroughStreamError>>;

pub enum ReplyBody {
    Full(Bytes),
    Stream(ChunkStream),
}

// The upstream reply on the streaming path: the router's or the SDK call's status, headers and body
pub struct StreamedReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: ReplyBody,
}

// The B3572 relay's chunks as a byte stream; the relay flushes its logging and closes itself when it ends
#[must_use]
pub fn relay_chunks(mut relay: Box<PassthroughRelay>) -> ChunkStream {
    async_stream::stream! {
        loop {
            match relay.next_chunk().await {
                Ok(Some(chunk)) => yield Ok(Bytes::from(chunk)),
                Ok(None) => break,
                Err(error) => {
                    yield Err(error);
                    break;
                }
            }
        }
    }
    .boxed()
}

// The passthrough branch of the streaming path: relay the stream, or buffer and rewrite it for a running guardrail
pub async fn stream_reply<Hooks, Hook>(
    scope: &ReplyScope<'_, Hooks, Hook>,
    upstream: StreamedReply,
    custom: &HeaderMap,
) -> Result<Response, ReplyError<Hook::Error>>
where
    Hooks: ReplyHooks,
    Hook: PostCallSuccessHook,
{
    let streaming_headers =
        merge_stream_headers(Some(upstream.headers.as_slice()), &header_pairs(custom)?);
    let chunks = match upstream.body {
        ReplyBody::Stream(chunks) => chunks,
        ReplyBody::Full(bytes) => {
            let view = UpstreamView {
                status: upstream.status,
                headers: &upstream.headers,
            };
            if let Some(answer) = buffered_reply(scope, view, &bytes, custom).await? {
                return Ok(answer);
            }
            let headers = header_map(&streaming_headers)?;
            return Ok(reply(upstream.status, Body::from(bytes), None, headers)?);
        }
    };
    let provider = scope
        .data
        .get("custom_llm_provider")
        .and_then(JsonValue::as_str);
    let endpoint = scope.data.get("endpoint").and_then(JsonValue::as_str);
    if scope.guardrail_runs && stream_rewritable(provider, endpoint) {
        return rewritten_stream(scope, chunks, custom).await;
    }
    let headers = header_map(&streaming_headers)?;
    let body = Body::from_stream(chunks);
    Ok(reply(
        upstream.status,
        body,
        event_stream_media(provider),
        headers,
    )?)
}

// Every chunk collected and rewritten, answered 200 with the custom headers minus content-length
async fn rewritten_stream<Hooks, Hook>(
    scope: &ReplyScope<'_, Hooks, Hook>,
    mut chunks: ChunkStream,
    custom: &HeaderMap,
) -> Result<Response, ReplyError<Hook::Error>>
where
    Hooks: ReplyHooks,
    Hook: PostCallSuccessHook,
{
    let mut collected = Vec::new();
    while let Some(chunk) = chunks.next().await {
        collected.extend_from_slice(&chunk.map_err(ReplyError::Relay)?);
    }
    let provider = scope
        .data
        .get("custom_llm_provider")
        .and_then(JsonValue::as_str);
    let rewritten = rewritten_body(scope, &Bytes::from(collected), provider).await?;
    let mut kept = custom.clone();
    kept.remove(CONTENT_LENGTH);
    let media = event_stream_media(provider);
    Ok(reply(200, Body::from(rewritten), media, kept)?)
}
