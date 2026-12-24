use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::json::AgentJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_stream::event_source::EventSourceRequest;
use betterlite_proxy::agent_endpoints::a2a_stream::{
    MEDIA_TYPE, MessageStreamRequest, SseResponse, relay_message_stream, relay_task_subscription,
};

use super::error::{Halt, InvokeError};
use super::forward::{converted_params, forward_body};
use super::prepare::{Prepared, no_url};
use super::served::ServedEvents;
use super::stream_hooks::A2aStreamHooks;
use super::{A2aRouteState, A2aServices, AuthFailure, Invocation};

const RESUBSCRIBE: &str = "tasks/resubscribe";

// _handle_stream_message: B4789 relays the agent's events through the shared generator with this request's hooks
pub fn message_stream<P: A2aServices>(
    state: &A2aRouteState<P>,
    call: &Invocation,
    params: AgentJson,
    prepared: Prepared,
) -> Result<Response, Halt<AuthFailure<P>>> {
    let hooks = request_hooks(state, call)?;
    let request = MessageStreamRequest {
        request_id: sent_id(&call.body_id),
        params,
        api_base: prepared.agent_url,
        litellm_params: Some(prepared.litellm_params),
        agent_id: Some(prepared.agent_id),
        metadata: Some(request_metadata(&call.data)),
        proxy_server_request: call.data.get("proxy_server_request").cloned(),
        agent_extra_headers: prepared.forwarding,
    };
    let converter = ServedEvents {
        version: prepared.served,
    };
    let relayed = relay_message_stream(
        &state.upstream,
        &converter,
        Some(&hooks),
        request,
        state.keepalive_seconds,
    );
    Ok(sse_response(relayed))
}

// tasks/resubscribe: the agent's SSE answer goes through the same generator, so agent guardrails see it too
pub fn resubscribe<P: A2aServices>(
    state: &A2aRouteState<P>,
    call: &Invocation,
    params: AgentJson,
    prepared: Prepared,
) -> Result<Response, Halt<AuthFailure<P>>> {
    let Some(agent_url) = prepared.agent_url else {
        return Ok(no_url(call));
    };
    let hooks = request_hooks(state, call)?;
    let converted = converted_params(params, prepared.served, RESUBSCRIBE);
    let request = EventSourceRequest {
        agent_url,
        body: forward_body(call, RESUBSCRIBE, converted),
        request_id: (!call.body_id.is_null()).then(|| call.body_id.clone()),
        extra_headers: prepared.forwarding.unwrap_or_default(),
    };
    let converter = ServedEvents {
        version: prepared.served,
    };
    let relayed = relay_task_subscription(
        &state.client,
        &converter,
        Some(&hooks),
        request,
        state.keepalive_seconds,
    );
    Ok(sse_response(relayed))
}

// SendMessageRequest(id=request_id if request_id is not None else "") for both the send and the stream
#[must_use]
pub fn sent_id(body_id: &AgentJson) -> AgentJson {
    if body_id.is_null() {
        AgentJson::String(String::new())
    } else {
        body_id.clone()
    }
}

// data.get("metadata", {}), which both the send and the stream entry points take
#[must_use]
pub fn request_metadata(data: &JsonMap) -> AgentJson {
    data.get("metadata")
        .cloned()
        .unwrap_or_else(|| AgentJson::Object(JsonMap::new()))
}

fn request_hooks<P: A2aServices>(
    state: &A2aRouteState<P>,
    call: &Invocation,
) -> Result<A2aStreamHooks<UserAPIKeyAuth, P::Hooks>, InvokeError<AuthFailure<P>>> {
    let request_data = serde_json::from_value(AgentJson::Object(call.data.clone()))
        .map_err(InvokeError::<AuthFailure<P>>::Data)?;
    Ok(A2aStreamHooks {
        generator: Arc::clone(&state.generator),
        key: call.key.clone(),
        request_data,
        parts: call.parts.clone(),
    })
}

// the relay's own headers are the keepalive pair, which only goes out with pings
fn sse_response(relayed: SseResponse) -> Response {
    let mut response = (
        [(CONTENT_TYPE, MEDIA_TYPE)],
        Body::from_stream(relayed.body),
    )
        .into_response();
    for (name, value) in relayed.headers {
        if let (Ok(header), Ok(text)) = (HeaderName::try_from(name), HeaderValue::try_from(value)) {
            response.headers_mut().insert(header, text);
        }
    }
    response
}
