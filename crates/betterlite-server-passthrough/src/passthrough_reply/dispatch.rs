use axum::body::Bytes;
use betterlite_server_guardrails::guardrails::bedrock_passthrough::event_stream::hook::{
    EventStreamError, PostCallSuccessHook, de_anonymize_event_stream,
};
use betterlite_server_guardrails::guardrails::bedrock_passthrough::routing::{
    EVENT_STREAM_MEDIA_TYPE, is_converse_endpoint, is_event_stream_content_type,
};

use super::parts::HookMaps;

// the one provider LiteLLM's LlmPassthroughRouteHandler has an event-stream handler for
const BEDROCK: &str = "bedrock";

// LlmPassthroughRouteHandler.is_event_stream_response
#[must_use]
pub fn is_event_stream(provider: Option<&str>, content_type: &str) -> bool {
    match provider {
        Some(BEDROCK) => is_event_stream_content_type(content_type),
        Some(_) | None => false,
    }
}

// LlmPassthroughRouteHandler.event_stream_media_type
#[must_use]
pub fn event_stream_media(provider: Option<&str>) -> Option<&'static str> {
    match provider {
        Some(BEDROCK) => Some(EVENT_STREAM_MEDIA_TYPE),
        Some(_) | None => None,
    }
}

// LlmPassthroughRouteHandler.supports_event_stream_de_anonymization; a missing endpoint is ""
#[must_use]
pub fn stream_rewritable(provider: Option<&str>, endpoint: Option<&str>) -> bool {
    match provider {
        Some(BEDROCK) => is_converse_endpoint(endpoint.unwrap_or_default()),
        Some(_) | None => false,
    }
}

// LlmPassthroughRouteHandler.de_anonymize_event_stream: only bedrock rewrites, every other provider keeps its bytes
pub async fn rewrite_event_stream<Hook>(
    body: Bytes,
    provider: Option<&str>,
    hook: &Hook,
    maps: &HookMaps,
) -> Result<Bytes, EventStreamError<Hook::Error>>
where
    Hook: PostCallSuccessHook,
{
    match provider {
        Some(BEDROCK) => de_anonymize_event_stream(&body, hook, &maps.key, &maps.data)
            .await
            .map(Bytes::from),
        Some(_) | None => {
            tracing::debug!(
                "LlmPassthroughRouteHandler: no event-stream handler for provider={}, leaving stream unmodified",
                provider.unwrap_or("None")
            );
            Ok(body)
        }
    }
}
