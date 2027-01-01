mod direct;
mod headers;
pub(super) mod stream;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_logging::logging_state::LoggingState;
use chrono::Utc;
use opentelemetry::{Context, context::FutureExt as _};

use self::stream::routed_answer;
use crate::app::inference::completion_target::CompletionError;
use crate::app::inference::gateway_compaction::GatewayCompaction;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::agents::AgentRoute;
use crate::app::inference::router_routing::completion::CompletionCall;
use crate::app::inference::router_routing::single::direct_timeout;
use crate::app::inference::router_routing::user_config::user_config_router;
use crate::custom_headers::input::CustomHeadersError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::server::error::ChatCallsError;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;

use super::blocked::Asked;
use super::call_hooks::CallFailure;
use super::failed_call::{hook_failed, routed_failure};
use super::failure::internal_failure;
use super::{CallContext, ChatRouteState, JsonMap, PreparedChat, Stepped};

const ACOMPLETION: &str = "acompletion";

#[derive(Debug, thiserror::Error)]
pub(super) enum RoutedError {
    #[error(transparent)]
    Body(#[from] serde_json::Error),
    #[error(transparent)]
    Headers(#[from] CustomHeadersError),
    #[error(transparent)]
    Logging(#[from] ResponseRewriteError),
    #[error(transparent)]
    Calls(#[from] Arc<ChatCallsError>),
    #[error(transparent)]
    Deployment(#[from] Box<CompletionError>),
    #[error("the routed chat call has no pre-call step")]
    Unstepped,
}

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
    match Box::pin(hooked_call(&steps, step, call.id)).await {
        Ok(outcome) => Box::pin(routed_answer(outcome, call, state, prepared))
            .await
            .unwrap_or_else(|error| internal_failure(&error.to_string(), call, None)),
        Err(CallFailure::Hook(error)) => {
            let asked = Asked::from(&prepared.request);
            Box::pin(hook_failed(error, step, asked, call, None)).await
        }
        Err(CallFailure::Call(error)) => Box::pin(routed_failure(error, step, call)).await,
    }
}

fn call_steps(step: &Stepped) -> Result<MessagesCallSteps, Box<RouterCallsError>> {
    let server = &step.server;
    let calls = router_calls(server).map_err(Box::new)?;
    let key = &step.hooked.hooks.key;
    let completion = CompletionCall {
        router: calls.completion,
        caller: Some(key.clone()),
        logging: Arc::clone(&step.hooked.logging),
        failure: Arc::clone(&step.failure),
        redactor: Arc::clone(&server.redactor),
        tasks: server.shared.http.tracker.clone(),
    };
    let dispatch: Arc<dyn MessagesDispatch> = Arc::new(completion.clone());
    let agents = AgentRoute {
        services: server.jwt_team_authorization.agents.clone(),
        key: Some(key.clone()),
        bridge: Arc::clone(&dispatch),
    };
    let routing = agents.routing(&server.shared, ACOMPLETION, calls.generic, Some(completion));
    let parts = MessagesCallParts {
        dispatch: if routing.is_none() {
            Arc::new(DirectChat {
                inner: dispatch,
                global: server.config.sections.routing_timeouts.global,
            })
        } else {
            dispatch
        },
        routing,
        read_through: server.model_read_through.read_through.clone(),
        mock: server.config.sections.mock_testing_params,
        user_model: server.shared.cli.user_model.clone(),
        user_config: user_config_router(server, Some(Arc::new(key.clone()))),
    };
    Ok(MessagesCallSteps::new(ACOMPLETION, parts))
}

struct DirectChat {
    inner: Arc<dyn MessagesDispatch>,
    global: RequestTimeout,
}

#[async_trait]
impl MessagesDispatch for DirectChat {
    async fn dispatch(
        &self,
        mut data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        // MessagesCallSteps must merge router_settings_override.timeout before the CLI fallback.
        direct_timeout(ACOMPLETION, &mut data, self.global);
        self.inner.dispatch(data, logging).await
    }
}

async fn hooked_call(
    steps: &MessagesCallSteps,
    step: &mut Stepped,
    call_id: &str,
) -> Result<MessagesOutcome, CallFailure<MessagesCallError>> {
    let hooked = &mut step.hooked;
    let compaction = GatewayCompaction::from(&step.parts);
    let admin = auth_is_proxy_admin(&hooked.hooks.key);
    let logging = Arc::clone(&hooked.logging);
    let data = hooked.data.clone();
    let stamped = async {
        let answer = Box::pin(steps.call(data, admin, Some(&logging))).await;
        hooked.answered_at = Utc::now().fixed_offset();
        answer
    }
    .with_context(Context::current_with_value(compaction));
    hooked
        .hooks
        .during(&mut hooked.data, call_id, stamped)
        .await
}
