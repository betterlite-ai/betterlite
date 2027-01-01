use std::sync::Arc;

use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::TryFutureExt as _;
use futures_util::future::try_join;
use tokio::sync::Mutex;

use super::GoogleAgents;
use super::calls::AgentDirectCall;
use crate::api::agents::collection_routes::processing::{AgentCall, AgentOperation};
use crate::api::llm_api_exception::convert::{Raised, RouteCallError};
use crate::api::llm_api_exception::{FailureCall, LlmApiFailure, handle_llm_api_exception};
use crate::app::inference::json_tail::{TailCall, finish_json};
use crate::app::inference::router_routing::router_routing;
use crate::app::inference::router_routing::user_config::UserConfigRouter;
use crate::failure_hook::ports::RequestStatus;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::proxy_logging::state::route_hooks::{during_call_hook, update_request_status};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CALL_ID: &str = "litellm_call_id";
const NO_STREAM: u16 = 500;

// _process_llm_request for one agent call; a failure reaches the exception mapping with self.data as the steps left it
pub(super) async fn processed(
    agents: &GoogleAgents,
    call: AgentCall<'_, UserAPIKeyAuth>,
) -> Response {
    let key = call.key;
    let mut data = call.data.clone();
    match Box::pin(attempt(agents, call, &mut data)).await {
        Ok(response) => response,
        Err(failure) => Box::pin(failed(agents, failure, data, key)).await,
    }
}

// _handle_llm_api_exception over the data, with the call id common_processing_pre_call_logic stamped on it
pub(super) async fn failed(
    agents: &GoogleAgents,
    failure: LlmApiFailure,
    data: JsonMap,
    key: &UserAPIKeyAuth,
) -> Response {
    let state = &agents.state;
    let call_id = data
        .get(CALL_ID)
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let call = FailureCall {
        key,
        data,
        call_id: call_id.as_deref(),
        model_id: None,
        version: Some(VERSION),
        redactor: &state.executor.redactor,
        notices: &state.proxy_diagnostics.notices,
        timing: state.config.sections.detailed_timing,
        logging: None,
    };
    let answer = handle_llm_api_exception(failure, call, &state.shared.proxy_logging).await;
    let include_call_id = state
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    answer.response(include_call_id)
}

async fn attempt(
    agents: &GoogleAgents,
    call: AgentCall<'_, UserAPIKeyAuth>,
    data: &mut JsonMap,
) -> Result<Response, LlmApiFailure> {
    let call_id = call.logging.litellm_call_id.clone();
    let steps = agent_steps(agents, call.operation, call.logging);
    let outcome = Box::pin(call_steps(agents, &steps, call.operation, call.key, data)).await?;
    let state = &agents.state;
    update_request_status(
        &state.shared.proxy_logging,
        &call_id,
        RequestStatus::Success,
    )
    .await;
    let (body, hidden) = match outcome {
        MessagesOutcome::Message { body, hidden } => (body, hidden),
        // AgentDirectCall answers JSON only, since the agent functions have no stream form
        MessagesOutcome::Stream { .. } => {
            return Err(LlmApiFailure::from(Raised {
                status: Some(NO_STREAM),
                message: "agent calls do not stream".to_owned(),
            }));
        }
    };
    let tail = TailCall {
        state,
        key: call.key,
        request: call.request,
        call_id: Some(&call_id),
        version: VERSION,
    };
    let answer = finish_json::<JsonValue, _>(&tail, data, body, hidden).await?;
    let mut response = (StatusCode::OK, AxumJson(answer.body)).into_response();
    response.headers_mut().extend(answer.headers);
    Ok(response)
}

// route_request for this call; built per call, since MessagesDispatch takes only the data and the logging state rides in the dispatch
fn agent_steps(
    agents: &GoogleAgents,
    operation: AgentOperation,
    logging: LoggingState,
) -> MessagesCallSteps {
    let route_type = <&'static str>::from(operation.route_type());
    let state = &agents.state;
    // LiteLLM's llm_router is None until a router is installed
    let routing = state.shared.router_views.current().is_some().then(|| {
        router_routing(
            route_type,
            Arc::clone(&state.shared.router),
            Arc::clone(&agents.generic),
        )
    });
    let direct: Arc<dyn MessagesDispatch> = Arc::new(AgentDirectCall {
        operation,
        state: Arc::clone(state),
        setup: Arc::clone(&agents.setup),
        logging: Mutex::new(logging),
    });
    MessagesCallSteps::new(
        route_type,
        MessagesCallParts {
            dispatch: Arc::clone(&direct),
            routing,
            read_through: None,
            mock: state.config.sections.mock_testing_params,
            user_model: None,
            // Router.acreate_agent and the other agent methods call litellm.interactions.agents directly once the Router is built
            user_config: Arc::new(UserConfigRouter {
                state: Arc::clone(state),
                caller: None,
                direct: Some(direct),
            }),
        },
    )
}

// gather(during_call_hook, route_request) over self.data: the first failure ends both, and what the hook writes stays on the data
async fn call_steps(
    agents: &GoogleAgents,
    steps: &MessagesCallSteps,
    operation: AgentOperation,
    key: &UserAPIKeyAuth,
    data: &mut JsonMap,
) -> Result<MessagesOutcome, LlmApiFailure> {
    let route_type = <&'static str>::from(operation.route_type());
    let routed = steps
        .call(data.clone(), auth_is_proxy_admin(key), None)
        .map_err(|error| LlmApiFailure::from(RouteCallError { route_type, error }));
    let proxy_logging = &agents.state.shared.proxy_logging;
    let call_type = HookCallType::Unlisted(route_type);
    let during = during_call_hook(proxy_logging, data, key, call_type).map_err(LlmApiFailure::from);
    let ((), outcome) = try_join(Box::pin(during), Box::pin(routed)).await?;
    Ok(outcome)
}
