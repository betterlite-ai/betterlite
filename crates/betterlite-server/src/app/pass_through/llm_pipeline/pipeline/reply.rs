use std::sync::Arc;

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::{PassthroughBody, PassthroughReply};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_passthrough::passthrough_processor::{
    BaseProcessCall, ProcessedReply, UpstreamReply,
};
use betterlite_server_passthrough::passthrough_reply::buffered::buffered_reply;
use betterlite_server_passthrough::passthrough_reply::gate::post_call_guardrail_runs;
use betterlite_server_passthrough::passthrough_reply::hooks::{
    ReplyHooks as _, ReplyScope, UpstreamView,
};
use betterlite_server_passthrough::passthrough_reply::parts::{PartsError, header_map};
use betterlite_server_passthrough::passthrough_reply::stream::{
    ReplyBody, StreamedReply, relay_chunks, stream_reply,
};

use super::{Held, LlmPipeline, VERSION};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::response_tail::{header_cost, header_input};
use crate::app::callbacks::post_call::ProxyPostCallHook;
use crate::app::pass_through::llm_pipeline::errors::PipelineError;
use crate::app::pass_through::llm_pipeline::hooks::ReplyHooksAdapter;
use crate::auth::auth_headers::lowercased_headers;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::proxy_logging::hook_ports::deployments::RouterGuardrails;
use crate::proxy_logging::state::callbacks::callbacks;
use crate::proxy_logging::state::route_hooks::post_call_success_hook;
use crate::routes::chat::call_hooks::overlay;

const STREAM: &str = "stream";

// The upstream reply _handle_non_streaming_allm_passthrough_route leaves to the normal path
pub(super) struct Unbuffered {
    status: u16,
    headers: Vec<(String, String)>,
    body: Bytes,
}

pub(super) enum Shaped {
    Answered(ProcessedReply),
    Unbuffered(Unbuffered),
}

// The passthrough branches of _process_llm_request after the call: the stream relay or rewrite, or the buffered rewrite
pub(super) async fn shaped<Router>(
    pipeline: &LlmPipeline,
    call: &BaseProcessCall<'_, UserAPIKeyAuth, Router>,
    held: &Held,
    reply: PassthroughReply,
) -> Result<Shaped, LlmApiFailure>
where
    Router: Sync,
{
    let shared = &pipeline.state.shared;
    let listed = callbacks(&shared.proxy_logging).await;
    let deployments = RouterGuardrails {
        router: Arc::clone(&shared.router),
    };
    let gate = post_call_guardrail_runs(&held.data, Some(&deployments), &listed);
    let request_headers = lowercased_headers(&call.request.headers);
    let de_anonymize = ProxyPostCallHook {
        logging: Arc::clone(&shared.proxy_logging),
    };
    let scope = ReplyScope {
        data: &held.data,
        key: call.key,
        request_headers: &request_headers,
        guardrail_runs: gate.map_err(PipelineError::from)?,
        hooks: pipeline.hooks.as_ref(),
        de_anonymize: &de_anonymize,
    };
    let custom = success_headers(pipeline, call.key, held, None)?;
    let streaming = held.data.get(STREAM) == Some(&JsonValue::Bool(true));
    Box::pin(branched(&scope, custom, reply, streaming)).await
}

// A stream, or any reply to a streaming request, takes the streaming branch; a full reply tries the buffered rewrite first
async fn branched(
    scope: &ReplyScope<'_, ReplyHooksAdapter, ProxyPostCallHook>,
    custom: HeaderMap,
    reply: PassthroughReply,
    streaming: bool,
) -> Result<Shaped, LlmApiFailure> {
    let PassthroughReply {
        status,
        headers,
        body,
    } = reply;
    let relayed = match body {
        PassthroughBody::Stream(relay) => ReplyBody::Stream(relay_chunks(relay)),
        PassthroughBody::Full(bytes) if streaming => ReplyBody::Full(*bytes),
        PassthroughBody::Full(bytes) => {
            let view = UpstreamView {
                status,
                headers: &headers,
            };
            let buffered = buffered_reply(scope, view, &bytes, &custom).await;
            return Ok(buffered.map_err(PipelineError::from)?.map_or_else(
                || {
                    Shaped::Unbuffered(Unbuffered {
                        status,
                        headers,
                        body: *bytes,
                    })
                },
                |answer| Shaped::Answered(ProcessedReply::Direct(answer)),
            ));
        }
    };
    let upstream = StreamedReply {
        status,
        headers,
        body: relayed,
    };
    Box::pin(streamed(scope, custom, upstream)).await
}

// The streaming branch: the response headers hook's answer over the custom headers, then the relay or the rewrite
async fn streamed(
    scope: &ReplyScope<'_, ReplyHooksAdapter, ProxyPostCallHook>,
    mut custom: HeaderMap,
    upstream: StreamedReply,
) -> Result<Shaped, LlmApiFailure> {
    let view = UpstreamView {
        status: upstream.status,
        headers: &upstream.headers,
    };
    let hooks = scope.hooks;
    let callback = hooks
        .response_headers(scope.data, scope.key, view, scope.request_headers)
        .await;
    overlay(&mut custom, callback);
    let answer = stream_reply(scope, upstream, &custom).await;
    let relayed = answer.map_err(PipelineError::from)?;
    Ok(Shaped::Answered(ProcessedReply::Streaming(relayed)))
}

// post_call_success_hook on the upstream reply, then the headers the route sets on its own response
pub(super) async fn unbuffered<Router>(
    pipeline: &LlmPipeline,
    call: &BaseProcessCall<'_, UserAPIKeyAuth, Router>,
    held: &mut Held,
    upstream: Unbuffered,
) -> Result<ProcessedReply, LlmApiFailure>
where
    Router: Sync,
{
    let proxy_logging = &pipeline.state.shared.proxy_logging;
    // the hook gets the httpx reply object, which no JSON value stands for, and the reply goes back unchanged
    post_call_success_hook(proxy_logging, &mut held.data, call.key, JsonValue::Null).await?;
    let cost = header_cost(&JsonMap::new(), &held.data);
    let mut headers = header_map(&upstream.headers).map_err(PipelineError::from)?;
    headers.extend(success_headers(pipeline, call.key, held, cost)?);
    let request_headers = lowercased_headers(&call.request.headers);
    let view = UpstreamView {
        status: upstream.status,
        headers: &upstream.headers,
    };
    let hooks = pipeline.hooks.as_ref();
    let callback = hooks
        .response_headers(&held.data, call.key, view, &request_headers)
        .await;
    overlay(&mut headers, callback);
    let status = StatusCode::from_u16(upstream.status).map_err(|source| PartsError::Status {
        status: upstream.status,
        source,
    });
    Ok(ProcessedReply::Upstream(UpstreamReply {
        status: status.map_err(PipelineError::from)?,
        headers,
        body: upstream.body,
    }))
}

// get_custom_headers over the call id, the data's model id and the version; the passthrough reply has no hidden params
fn success_headers(
    pipeline: &LlmPipeline,
    key: &UserAPIKeyAuth,
    held: &Held,
    cost: Option<JsonValue>,
) -> Result<HeaderMap, LlmApiFailure> {
    let view = KeyHeaderView::from_key(key).map_err(PipelineError::from)?;
    let mut input = header_input(
        view,
        held.call_id.as_deref(),
        &JsonMap::new(),
        &held.data,
        cost,
    );
    input.version = Some(VERSION.to_owned());
    let timing = pipeline.state.config.sections.detailed_timing;
    Ok(custom_headers(&input, timing))
}
