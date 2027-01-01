mod direct;
mod tail;

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::TryFutureExt as _;
use futures_util::future::try_join;

use self::direct::InteractionDirect;
use self::tail::{Caller, StreamTail, json_tail, stream_tail};
use crate::api::interaction_routes::processing::{
    InteractionCall, InteractionProcessing, Operation,
};
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::api::llm_api_exception::{
    FailureCall, LlmApiFailure, handle_llm_api_exception, logged_model_id,
};
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_routing::{RouterRouting, table_call_type};
use crate::failure_hook::ports::RequestStatus;
use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::proxy_logging::state::route_hooks::{during_call_hook, update_request_status};
use crate::route_read_through::{ModelReadThrough, route_with_read_through};
use crate::state::ServerState;

const CALL_ID: &str = "litellm_call_id";

// ProxyBaseLLMRequestProcessing for the four interaction routes, built once when the routes mount
pub struct InteractionProcessor {
    state: Arc<ServerState>,
    calls: Arc<RouterCalls>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
    mock: MockTestingParams,
    user_model: Option<String>,
}

impl InteractionProcessor {
    #[must_use]
    pub fn new(state: &Arc<ServerState>, calls: &RouterCalls) -> Self {
        Self {
            state: Arc::clone(state),
            calls: Arc::new(calls.clone()),
            read_through: state.model_read_through.read_through.clone(),
            mock: state.config.sections.mock_testing_params,
            user_model: state.shared.cli.user_model.clone(),
        }
    }

    // _process_llm_request for one call; a failure reaches the exception mapping with self.data as the steps left it
    async fn processed(&self, call: InteractionCall<'_>) -> Response {
        let InteractionCall {
            data,
            logging,
            request,
            key,
            operation,
            client_model,
            version,
        } = call;
        let mut data = data.clone();
        // the pre-call step's logging object, which every step and both tails share as the request's own
        let logging = Arc::new(Mutex::new(logging));
        let caller = Caller {
            key,
            request,
            client_model,
            version,
        };
        match Box::pin(self.attempt(&caller, operation, &mut data, &logging)).await {
            Ok(response) => response,
            Err(failure) => Box::pin(self.failed(failure, data, key, Some(&logging))).await,
        }
    }

    // _handle_llm_api_exception over the data, with the call id common_processing_pre_call_logic stamped on it
    async fn failed(
        &self,
        failure: LlmApiFailure,
        data: JsonMap,
        key: &UserAPIKeyAuth,
        logging: Option<&Arc<Mutex<LoggingState>>>,
    ) -> Response {
        let state = &self.state;
        let call_id = data
            .get(CALL_ID)
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let model_id = logging
            .and_then(|held| logged_model_id(&held.lock().unwrap_or_else(PoisonError::into_inner)));
        let call = FailureCall {
            key,
            data,
            call_id: call_id.as_deref(),
            model_id: model_id.as_deref(),
            version: Some(env!("CARGO_PKG_VERSION")),
            redactor: &state.executor.redactor,
            notices: &state.proxy_diagnostics.notices,
            timing: state.config.sections.detailed_timing,
            logging: None,
        };
        let answer = handle_llm_api_exception(failure, call, &state.shared.proxy_logging).await;
        let sections = &state.config.sections;
        answer.response(sections.error_body_call_id.include_call_id_in_error_body)
    }

    async fn attempt(
        &self,
        caller: &Caller<'_>,
        operation: Operation,
        data: &mut JsonMap,
        logging: &Arc<Mutex<LoggingState>>,
    ) -> Result<Response, LlmApiFailure> {
        let call_id = logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .litellm_call_id
            .clone();
        let outcome = Box::pin(self.call_steps(caller, operation, data, logging)).await?;
        let proxy_logging = &self.state.shared.proxy_logging;
        update_request_status(proxy_logging, &call_id, RequestStatus::Success).await;
        match outcome {
            MessagesOutcome::Message { body, hidden } => {
                json_tail(&self.state, caller, data, &call_id, body, hidden).await
            }
            MessagesOutcome::Stream { source, hidden } => {
                let tail = StreamTail {
                    caller,
                    call_id: &call_id,
                    logging,
                };
                stream_tail(&self.state, &tail, data, source, hidden).await
            }
        }
    }

    // route_request's single attempt; built per attempt, since LiteLLM reads proxy_server.llm_router again for the read-through retry
    fn steps(
        &self,
        route_type: &'static str,
        operation: Operation,
        caller: Arc<UserAPIKeyAuth>,
    ) -> MessagesCallSteps {
        let shared = &self.state.shared;
        // LiteLLM's llm_router is None until a router is installed
        let routing = shared.router_views.current().is_some().then(|| {
            RouterRouting::table(
                route_type,
                table_call_type(route_type).unwrap_or(route_type),
                Arc::clone(&shared.router),
                &self.calls,
                Some(Arc::clone(&caller)),
            )
        });
        MessagesCallSteps::new(
            route_type,
            MessagesCallParts {
                dispatch: Arc::new(InteractionDirect {
                    operation,
                    calls: Arc::clone(&self.calls.interactions),
                    caller,
                    state: Arc::clone(&self.state),
                }),
                routing,
                read_through: None,
                mock: self.mock,
                user_model: self.user_model.clone(),
            },
        )
    }

    // gather(during_call_hook, route_request) over self.data: the first failure ends both, and what the hook writes stays on the data
    async fn call_steps(
        &self,
        caller: &Caller<'_>,
        operation: Operation,
        data: &mut JsonMap,
        logging: &Arc<Mutex<LoggingState>>,
    ) -> Result<MessagesOutcome, LlmApiFailure> {
        let route_type = <&'static str>::from(operation.route());
        let source = data.clone();
        let admin = auth_is_proxy_admin(caller.key);
        let key = Arc::new(caller.key.clone());
        let model = data
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        // the AsyncFn bound cannot prove Send for a captured reference, so each attempt's future owns its reads
        let attempt = move || {
            let steps = self.steps(route_type, operation, Arc::clone(&key));
            let source = source.clone();
            let logging = Arc::clone(logging);
            async move { steps.call(source, admin, Some(&logging)).await }
        };
        let reader = self.read_through.as_deref();
        let routed = route_with_read_through(model.as_deref(), reader, attempt)
            .map_err(|error| LlmApiFailure::from(RouteCallError { route_type, error }));
        let call_type = match operation {
            Operation::Create => HookCallType::Known(CallType::AcreateInteraction),
            Operation::Get | Operation::Delete | Operation::Cancel => {
                HookCallType::Unlisted(route_type)
            }
        };
        let proxy_logging = &self.state.shared.proxy_logging;
        let during = during_call_hook(proxy_logging, data, caller.key, call_type)
            .map_err(LlmApiFailure::from);
        let ((), outcome) = try_join(Box::pin(during), Box::pin(routed)).await?;
        Ok(outcome)
    }
}

#[async_trait]
impl InteractionProcessing for InteractionProcessor {
    // the processor answers its own failures, since _handle_llm_api_exception reads self.data as the call steps left it
    async fn process(&self, call: InteractionCall<'_>) -> Result<Response, LlmApiFailure> {
        Ok(Box::pin(self.processed(call)).await)
    }

    async fn handle_exception(
        &self,
        failure: LlmApiFailure,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
    ) -> Response {
        Box::pin(self.failed(failure, data.clone(), key, None)).await
    }
}
