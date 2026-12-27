use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_a2a::send_params::build_message_send_params;
use betterlite_a2a::version_convert::normalize_jsonrpc_response;
use betterlite_core::agents::json::AgentJson;
use betterlite_proxy::agent_endpoints::a2a_forwarding::jsonrpc_error;
use betterlite_proxy::agent_endpoints::a2a_stream::framing::INVALID_PARAMS;

use super::error::Halt;
use super::forward::{EXTENDED_CARD, PUSH_CONFIG_SET, dumped, forward_task, hook_success};
use super::ports::SendRequest;
use super::prepare::{Prepared, prepare};
use super::request::read_call;
use super::streams::{message_stream, relay, request_metadata, resubscribe, sent_id};
use super::{A2aRouteState, A2aServices, AuthFailure, Invocation};

const METHOD_NOT_FOUND: i64 = -32_601;
const SEND: &str = "message/send";
const FORWARDED: [&str; 8] = [
    "tasks/get",
    "tasks/list",
    "tasks/cancel",
    PUSH_CONFIG_SET,
    "tasks/pushNotificationConfig/get",
    "tasks/pushNotificationConfig/list",
    "tasks/pushNotificationConfig/delete",
    EXTENDED_CARD,
];

// invoke_agent_a2a's try block: read the call, check the agent, run the pre-call step, then route on the method
pub async fn invoke<P>(
    state: &A2aRouteState<P>,
    call: &mut Invocation,
    bytes: &[u8],
) -> Result<Response, Halt<AuthFailure<P>>>
where
    P: A2aServices,
{
    let rpc = read_call::<AuthFailure<P>>(call, bytes)?;
    let prepared = Box::pin(prepare(state, call, &rpc)).await?;
    match rpc.method.as_str() {
        SEND => Box::pin(send_message(state, call, rpc.params, prepared)).await,
        "message/stream" => relay(
            state,
            call,
            prepared.served,
            message_stream(call, rpc.params, prepared),
        ),
        "tasks/resubscribe" => {
            let served = prepared.served;
            match resubscribe(call, rpc.params, prepared) {
                Ok(stream) => relay(state, call, served, stream),
                Err(answer) => Ok(*answer),
            }
        }
        method if FORWARDED.contains(&method) => {
            Box::pin(forward_task(state, call, rpc, &prepared)).await
        }
        method => {
            let message = format!("Method '{method}' not found");
            let answer = Json(jsonrpc_error(&call.body_id, METHOD_NOT_FOUND, &message));
            Ok((StatusCode::BAD_REQUEST, answer).into_response())
        }
    }
}

// the success log waits until the success hook ran, so guardrail results reach the spend log
async fn send_message<P>(
    state: &A2aRouteState<P>,
    call: &mut Invocation,
    params: AgentJson,
    mut prepared: Prepared,
) -> Result<Response, Halt<AuthFailure<P>>>
where
    P: A2aServices,
{
    let send_params = match build_message_send_params(&params) {
        Ok(send_params) => send_params,
        Err(error) => {
            let message = format!("Invalid params: {error}");
            let answer = Json(jsonrpc_error(&call.body_id, INVALID_PARAMS, &message));
            return Ok((StatusCode::BAD_REQUEST, answer).into_response());
        }
    };
    let request = SendRequest {
        request_id: sent_id(&call.body_id),
        params: send_params,
        model: prepared.model,
        api_base: prepared.agent_url,
        litellm_params: prepared.litellm_params,
        agent_id: prepared.agent_id,
        metadata: request_metadata(&call.data),
        proxy_server_request: call.data.get("proxy_server_request").cloned(),
        agent_extra_headers: prepared.forwarding,
    };
    prepared.logging.deferred.defer_async_logging = true;
    let response = state.send.send(request, &mut prepared.logging).await?;
    // LiteLLM enqueues the parked success log in a finally block, so it goes out even when the hook raised
    let hooked = Box::pin(hook_success(state, call, &response)).await;
    state.send.enqueue_deferred(&mut prepared.logging);
    let answer = normalize_jsonrpc_response(dumped(hooked?), prepared.served, SEND);
    Ok(Json(answer).into_response())
}
