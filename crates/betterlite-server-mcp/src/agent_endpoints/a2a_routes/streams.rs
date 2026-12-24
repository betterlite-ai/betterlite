use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_a2a::agent_card::ProtocolVersion;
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

// the two agent streams the invoke route relays: message/stream to the agent's SDK, tasks/resubscribe to its SSE URL
pub enum StreamRequest {
    Message(Box<MessageStreamRequest>),
    Subscription(EventSourceRequest),
}

// _handle_stream_message: B4789 relays the agent's events through the shared generator with this request's hooks
#[must_use]
pub fn message_stream(call: &Invocation, params: AgentJson, prepared: Prepared) -> StreamRequest {
    StreamRequest::Message(Box::new(MessageStreamRequest {
        request_id: sent_id(&call.body_id),
        params,
        api_base: prepared.agent_url,
        litellm_params: Some(prepared.litellm_params),
        agent_id: Some(prepared.agent_id),
        metadata: Some(request_metadata(&call.data)),
        proxy_server_request: call.data.get("proxy_server_request").cloned(),
        agent_extra_headers: prepared.forwarding,
    }))
}

// tasks/resubscribe: the agent's SSE answer goes through the same generator, so agent guardrails see it too; without an agent URL it answers no_url
pub fn resubscribe(
    call: &Invocation,
    params: AgentJson,
    prepared: Prepared,
) -> Result<StreamRequest, Box<Response>> {
    let Some(agent_url) = prepared.agent_url else {
        return Err(Box::new(no_url(call)));
    };
    let converted = converted_params(params, prepared.served, RESUBSCRIBE);
    let request = EventSourceRequest {
        agent_url,
        body: forward_body(call, RESUBSCRIBE, converted),
        request_id: (!call.body_id.is_null()).then(|| call.body_id.clone()),
        extra_headers: prepared.forwarding.unwrap_or_default(),
    };
    Ok(StreamRequest::Subscription(request))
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

// data.get("metadata", {}): both the send and the stream entry points take it
#[must_use]
pub fn request_metadata(data: &JsonMap) -> AgentJson {
    data.get("metadata")
        .cloned()
        .unwrap_or_else(|| AgentJson::Object(JsonMap::new()))
}

// both streams go through the served version's converter and this request's hooks
pub fn relay<P>(
    state: &A2aRouteState<P>,
    call: &Invocation,
    served: ProtocolVersion,
    stream: StreamRequest,
) -> Result<Response, Halt<AuthFailure<P>>>
where
    P: A2aServices,
{
    let request_data = serde_json::from_value(AgentJson::Object(call.data.clone()))
        .map_err(InvokeError::<AuthFailure<P>>::Data)?;
    let hooks = A2aStreamHooks {
        generator: Arc::clone(&state.generator),
        key: call.key.clone(),
        request_data,
        parts: call.parts.clone(),
    };
    let converter = ServedEvents { version: served };
    let relayed = match stream {
        StreamRequest::Message(request) => relay_message_stream(
            &state.upstream,
            &converter,
            Some(&hooks),
            *request,
            state.keepalive_seconds,
        ),
        StreamRequest::Subscription(request) => relay_task_subscription(
            &state.client,
            &converter,
            Some(&hooks),
            request,
            state.keepalive_seconds,
        ),
    };
    Ok(sse_response(relayed))
}

// the relay's own headers are the keepalive pair, and it only goes out with pings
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
