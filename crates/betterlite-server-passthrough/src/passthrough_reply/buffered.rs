use axum::body::{Body, Bytes};
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http::passthrough::get_response_headers;
use betterlite_server_guardrails::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook;

use super::dispatch::{is_event_stream, rewrite_event_stream};
use super::error::ReplyError;
use super::hooks::{ReplyHooks, ReplyScope, UpstreamView};
use super::parts::{HookMaps, PartsError, header_map, header_text, reply};

const JSON_MEDIA_TYPE: &str = "application/json";

// _handle_non_streaming_allm_passthrough_route: None leaves the reply to the normal path
pub async fn buffered_reply<Hooks, Hook>(
    scope: &ReplyScope<'_, Hooks, Hook>,
    upstream: UpstreamView<'_>,
    body: &Bytes,
    custom: &HeaderMap,
) -> Result<Option<Response>, ReplyError<Hook::Error>>
where
    Hooks: ReplyHooks,
    Hook: PostCallSuccessHook,
{
    if !scope.guardrail_runs || upstream.status >= 300 {
        return Ok(None);
    }
    let content_type = header_text(upstream.headers, "content-type");
    let provider = scope
        .data
        .get("custom_llm_provider")
        .and_then(JsonValue::as_str);
    let event_stream = is_event_stream(provider, &content_type);
    if !event_stream && !content_type.contains(JSON_MEDIA_TYPE) {
        return Ok(None);
    }
    let headers = reply_headers(scope, upstream, custom).await?;
    let (content, media) = if event_stream {
        let rewritten = rewritten_body(scope, body, provider).await?;
        (rewritten, content_type.as_str())
    } else {
        (json_content(scope, body).await?, JSON_MEDIA_TYPE)
    };
    let answer = reply(upstream.status, Body::from(content), Some(media), headers)?;
    Ok(Some(answer))
}

// _handle_event_stream_allm_passthrough_route: the body rewritten through the provider's de-anonymize handler
pub(super) async fn rewritten_body<Hooks, Hook>(
    scope: &ReplyScope<'_, Hooks, Hook>,
    body: &Bytes,
    provider: Option<&str>,
) -> Result<Bytes, ReplyError<Hook::Error>>
where
    Hooks: ReplyHooks,
    Hook: PostCallSuccessHook,
{
    let maps = HookMaps::read(scope.data, scope.key)?;
    rewrite_event_stream(body.clone(), provider, scope.de_anonymize, &maps)
        .await
        .map_err(ReplyError::EventStream)
}

// get_response_headers over the upstream and custom headers, then the response headers hook's answer laid over them
async fn reply_headers<Hooks, Hook>(
    scope: &ReplyScope<'_, Hooks, Hook>,
    upstream: UpstreamView<'_>,
    custom: &HeaderMap,
) -> Result<HeaderMap, PartsError>
where
    Hooks: ReplyHooks,
    Hook: PostCallSuccessHook,
{
    let mut headers = get_response_headers(&header_map(upstream.headers)?, None, Some(custom));
    let callback: Vec<(String, String)> = scope
        .hooks
        .response_headers(scope.data, scope.key, upstream, scope.request_headers)
        .await
        .into_iter()
        .collect();
    for (name, value) in &header_map(&callback)? {
        headers.insert(name.clone(), value.clone());
    }
    Ok(headers)
}

// A body that is not JSON goes out as it came; a hook answer that is not an object keeps the original bytes
async fn json_content<Hooks, Hook>(
    scope: &ReplyScope<'_, Hooks, Hook>,
    body: &Bytes,
) -> Result<Bytes, ReplyError<Hook::Error>>
where
    Hooks: ReplyHooks,
    Hook: PostCallSuccessHook,
{
    let parsed = str::from_utf8(body)
        .ok()
        .and_then(|text| serde_json::from_str::<JsonValue>(text).ok());
    let Some(parsed_body) = parsed else {
        return Ok(body.clone());
    };
    let processed = scope
        .hooks
        .success_json(scope.data, scope.key, parsed_body)
        .await
        .map_err(ReplyError::Hook)?;
    // type(processed).__name__, as LiteLLM's debug line prints it
    let returned = match &processed {
        JsonValue::Object(_) => return Ok(Bytes::from(processed.to_string())),
        JsonValue::Null => "NoneType",
        JsonValue::Bool(_) => "bool",
        JsonValue::Number(number) if number.is_f64() => "float",
        JsonValue::Number(_) => "int",
        JsonValue::String(_) => "str",
        JsonValue::Array(_) => "list",
    };
    tracing::debug!(
        "allm_passthrough_route: post_call_success_hook returned {returned}, leaving JSON response unmodified"
    );
    Ok(body.clone())
}
