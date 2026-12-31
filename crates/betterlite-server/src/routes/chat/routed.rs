mod direct;
mod headers;
mod stream;

use std::sync::{Arc, PoisonError};

use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::router_observations::success::RequestFacts;
use chrono::Utc;

use self::direct::ChatDirect;
use self::headers::{RoutedHeadersError, routed_headers};
use self::stream::routed_stream;
use crate::app::inference::completion_target::CompletionError;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::RouterRouting;
use crate::app::inference::router_routing::agents::AgentRoute;
use crate::app::inference::router_routing::completion::CompletionCall;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::router_views::RouterViews;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

use super::answer::{Answer, answered};
use super::cached::store_answer;
use super::call_hooks::{CallFailure, Hooked};
use super::failed_call::{hook_failed, routed_failure};
use super::failure::internal_failure;
use super::{CallContext, ChatRouteState, PreparedChat, Stepped};

const ACOMPLETION: &str = "acompletion";

// the boxed sources keep the error under result_large_err's limit
#[derive(Debug, thiserror::Error)]
pub(super) enum RoutedError {
    #[error(transparent)]
    Router(#[from] Box<RouterCallsError>),
    #[error(transparent)]
    Headers(#[from] Box<RoutedHeadersError>),
    #[error(transparent)]
    Encode(#[from] serde_json::Error),
    #[error(transparent)]
    Calls(#[from] Arc<ChatCallsError>),
    #[error(transparent)]
    Deployment(#[from] Box<CompletionError>),
    #[error("the routed chat call has no pre-call step")]
    Unstepped,
}

// base_process_llm_request's route_request with route type acompletion: the router when one is installed, the direct call otherwise
pub(super) async fn router_chat(
    state: &ChatRouteState,
    mut prepared: PreparedChat,
    call: &CallContext<'_>,
) -> Response {
    let Some(step) = prepared.stepped.as_mut() else {
        return internal_failure(&RoutedError::Unstepped.to_string(), call, None);
    };
    let steps = match call_steps(step) {
        Ok(steps) => steps,
        Err(error) => return internal_failure(&error.to_string(), call, None),
    };
    let streaming = prepared.request.stream;
    step.exit
        .defer_for_guardrails(&step.hooked.logging, streaming)
        .await;
    step.hooked.prepare_chat_log();
    match Box::pin(hooked_call(&steps, &mut step.hooked, call.id)).await {
        Ok(MessagesOutcome::Message { body, hidden }) => {
            Box::pin(routed_message(&body, &hidden, call, prepared)).await
        }
        Ok(MessagesOutcome::Stream { source, hidden }) => {
            Box::pin(routed_stream(source, &hidden, call, state, prepared)).await
        }
        Err(CallFailure::Hook(error)) => {
            Box::pin(hook_failed(error, step, &prepared.request, call, None)).await
        }
        Err(CallFailure::Call(error)) => Box::pin(routed_failure(error, step, call)).await,
    }
}

// the request's steps: the direct litellm.acompletion, the router's routing when a router is installed, and the model read-through
fn call_steps(step: &Stepped) -> Result<MessagesCallSteps, RoutedError> {
    let server = &step.server;
    let dispatch: Arc<dyn MessagesDispatch> = Arc::new(ChatDirect {
        server: Arc::clone(server),
        logging: Arc::clone(&step.hooked.logging),
    });
    let routing = router_routing(server, step, &dispatch)?;
    let parts = MessagesCallParts {
        dispatch,
        routing,
        read_through: server.model_read_through.read_through.clone(),
        mock: server.config.sections.mock_testing_params,
        user_model: None,
    };
    Ok(MessagesCallSteps::new(ACOMPLETION, parts))
}

// LiteLLM's llm_router is None until a router is installed
fn router_routing(
    server: &Arc<ServerState>,
    step: &Stepped,
    dispatch: &Arc<dyn MessagesDispatch>,
) -> Result<Option<Arc<dyn MessagesRouting>>, RoutedError> {
    if server.shared.router_views.current().is_none() {
        return Ok(None);
    }
    let calls = router_calls(server).map_err(Box::new)?;
    let key = &step.hooked.hooks.key;
    Ok(Some(Arc::new(RouterRouting {
        route_type: ACOMPLETION,
        views: RouterViews {
            handle: Arc::clone(&server.shared.router),
        },
        generic: calls.generic,
        completion: Some(CompletionCall {
            router: calls.completion,
            caller: Some(key.clone()),
            tasks: server.shared.http.tracker.clone(),
        }),
        agents: Some(AgentRoute {
            services: server.jwt_team_authorization.agents.clone(),
            key: Some(key.clone()),
            bridge: Arc::clone(dispatch),
        }),
    })))
}

// gather(during_call_hook, route_request) over the hooked data, stamping the instant the call answered
async fn hooked_call(
    steps: &MessagesCallSteps,
    hooked: &mut Hooked,
    call_id: &str,
) -> Result<MessagesOutcome, CallFailure<MessagesCallError>> {
    let admin = auth_is_proxy_admin(&hooked.hooks.key);
    let logging = Arc::clone(&hooked.logging);
    let data = hooked.data.clone();
    let stamped = async {
        let answer = Box::pin(steps.call(data, admin, Some(&logging))).await;
        hooked.answered_at = Utc::now().fixed_offset();
        answer
    };
    hooked
        .hooks
        .during(&mut hooked.data, call_id, stamped)
        .await
}

// a router's answer: the success headers from its hidden params, the cache store, then the answer path every chat reply takes
async fn routed_message(
    body: &JsonMap,
    hidden: &JsonMap,
    call: &CallContext<'_>,
    prepared: PreparedChat,
) -> Response {
    let read = success_parts(body, hidden, call, &prepared);
    let (headers, encoded, group) = match read {
        Ok(parts) => parts,
        Err(error) => return internal_failure(&error.to_string(), call, None),
    };
    store_answer(&prepared, &encoded);
    let deployment_name = hidden.get("litellm_model_name").and_then(JsonValue::as_str);
    let facts = RequestFacts {
        model_group: group.as_deref(),
        deployment_name: deployment_name.unwrap_or_default(),
        deployment_id: hidden.get("model_id").and_then(JsonValue::as_str),
    };
    let answer = Answer {
        headers,
        body: encoded,
        hidden,
        facts,
        deployment: None,
    };
    Box::pin(answered(answer, call, prepared)).await
}

type SuccessParts = (HeaderMap, Vec<u8>, Option<String>);

fn success_parts(
    body: &JsonMap,
    hidden: &JsonMap,
    call: &CallContext<'_>,
    prepared: &PreparedChat,
) -> Result<SuccessParts, RoutedError> {
    let step = prepared.stepped.as_ref().ok_or(RoutedError::Unstepped)?;
    let state = step
        .hooked
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (headers, group) = routed_headers(step, &state, hidden, call.id).map_err(Box::new)?;
    Ok((headers, serde_json::to_vec(body)?, group))
}
