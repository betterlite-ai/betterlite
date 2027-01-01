mod direct;
mod tests;

use std::mem::take;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::TryFutureExt as _;
use futures_util::future::try_join;

use self::direct::VectorFileDirect;
use super::calls::FileRoute;
use crate::api::llm_api_exception::convert::{Raised, RouteCallError};
use crate::api::llm_api_exception::{FailureCall, LlmApiFailure, handle_llm_api_exception};
use crate::api::vector_file_routes::processing::{
    ProcessorSettings, VectorFileCall, VectorFileProcessing, VectorFileReply,
};
use crate::app::inference::json_tail::{PipelineError, TailCall, finish_json};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_routing::calls_routing;
use crate::failure_hook::ports::RequestStatus;
use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::route_hooks::{during_call_hook, update_request_status};
use crate::route_read_through::{ModelReadThrough, route_with_read_through};
use crate::state::ServerState;

const CALL_ID: &str = "litellm_call_id";
const NO_STREAM: u16 = 500;
const ROUTER_OVERRIDES: [&str; 2] = ["router_settings_override", "_router_weights"];

// ProxyBaseLLMRequestProcessing for the six attached-file routes, built once when the routes mount
pub struct VectorFileProcessor {
    state: Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    router_calls: Arc<RouterCalls>,
    read_through: Option<Arc<dyn ModelReadThrough>>,
    mock: MockTestingParams,
    user_model: Option<String>,
    cli_base: Option<String>,
}

// the six route types the file routes pass; anything else never reaches the pre-call
fn file_call(route_type: RouteType) -> Result<FileRoute, LlmApiFailure> {
    let name = <&'static str>::from(route_type);
    name.parse::<FileRoute>().map_err(|_error| {
        LlmApiFailure::from(Raised {
            status: None,
            message: format!("{name} is not a vector store file call"),
        })
    })
}

impl VectorFileProcessor {
    #[must_use]
    pub fn new(state: &Arc<ServerState>, calls: &RouterCalls) -> Self {
        let sections = &state.config.sections;
        let shared = &state.shared;
        Self {
            state: Arc::clone(state),
            pre_call: pre_call_step(state),
            router_calls: Arc::new(calls.clone()),
            read_through: state.model_read_through.read_through.clone(),
            mock: sections.mock_testing_params,
            user_model: shared.cli.user_model.clone(),
            cli_base: shared.cli.cli_overrides.api_base.clone(),
        }
    }

    async fn attempt(
        &self,
        call: &VectorFileCall<'_>,
        held: &mut JsonMap,
    ) -> Result<VectorFileReply, LlmApiFailure> {
        let route = file_call(call.route_type)?;
        let supplied = ROUTER_OVERRIDES.map(|name| held.get(name).cloned());
        let input = PreCallInput {
            data: take(held),
            request: call.request,
            key: call.key,
            route_type: call.route_type,
            version: call.settings.version.as_deref(),
            model: call.model,
            skip_guardrails: false,
        };
        // common_processing_pre_call_logic; from here self.data is the step's output, also when the step refuses
        let logging = match Box::pin(self.pre_call.pre_call(input)).await {
            Ok(PreCallOutput { data, logging }) => {
                *held = data;
                logging
            }
            Err(error) => {
                *held = error.data;
                return Err(LlmApiFailure::from(error.failure));
            }
        };
        // the hierarchical router settings phase runs only with llm_router set, so without one the request's own overrides stand
        if self.state.shared.router_views.current().is_none() {
            for (name, value) in ROUTER_OVERRIDES.into_iter().zip(supplied) {
                match value {
                    Some(original) => {
                        held.insert(name.to_owned(), original);
                    }
                    None => {
                        held.remove(name);
                    }
                }
            }
        }
        let call_id = logging.litellm_call_id.clone();
        let lent = Arc::new(Mutex::new(logging));
        let outcome = Box::pin(self.call_steps(route, call, held, &lent)).await?;
        let proxy_logging = &self.state.shared.proxy_logging;
        update_request_status(proxy_logging, &call_id, RequestStatus::Success).await;
        Box::pin(self.replied(call, held, &call_id, outcome)).await
    }

    // the JSON tail the Google pipelines share: the success hook, the custom and hooked headers and the size check
    async fn replied(
        &self,
        call: &VectorFileCall<'_>,
        held: &mut JsonMap,
        call_id: &str,
        outcome: MessagesOutcome,
    ) -> Result<VectorFileReply, LlmApiFailure> {
        let (body, hidden) = match outcome {
            MessagesOutcome::Message { body, hidden } => (body, hidden),
            // VectorFileDirect answers JSON only, since the six SDK functions have no stream form
            MessagesOutcome::Stream { .. } => {
                return Err(LlmApiFailure::from(Raised {
                    status: Some(NO_STREAM),
                    message: "vector store file calls do not stream".to_owned(),
                }));
            }
        };
        let tail = TailCall {
            state: &self.state,
            key: call.key,
            request: call.request,
            call_id: Some(call_id),
            version: call.settings.version.as_deref().unwrap_or_default(),
        };
        let answer = finish_json::<Json>(&tail, held, body, hidden).await?;
        Ok(VectorFileReply {
            headers: answer.headers,
            body: answer.body,
        })
    }

    // route_request's single attempt; built per attempt, since LiteLLM reads proxy_server.llm_router again for the read-through retry
    fn steps(&self, route: FileRoute) -> MessagesCallSteps {
        let route_type = <&'static str>::from(route);
        let shared = &self.state.shared;
        // LiteLLM's llm_router is None until a router is installed
        let routing = shared
            .router_views
            .current()
            .is_some()
            .then(|| calls_routing(route_type, Arc::clone(&shared.router), &self.router_calls));
        let parts = MessagesCallParts {
            dispatch: Arc::new(VectorFileDirect {
                route,
                call_types: Arc::clone(&self.router_calls.call_types),
                cli_base: self.cli_base.clone(),
            }),
            routing,
            read_through: None,
            mock: self.mock,
            user_model: self.user_model.clone(),
        };
        MessagesCallSteps::new(route_type, parts)
    }

    // gather(during_call_hook, route_request) over self.data: the first failure ends both, and what the hook writes stays on the data
    async fn call_steps(
        &self,
        route: FileRoute,
        call: &VectorFileCall<'_>,
        held: &mut JsonMap,
        logging: &Arc<Mutex<LoggingState>>,
    ) -> Result<MessagesOutcome, LlmApiFailure> {
        let route_type = <&'static str>::from(route);
        let source = held.clone();
        let admin = auth_is_proxy_admin(call.key);
        let model = held
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        // the AsyncFn bound cannot prove Send for a captured reference, so each attempt's future owns its reads
        let attempt = move || {
            let steps = self.steps(route);
            let data = source.clone();
            let shared = Arc::clone(logging);
            async move { steps.call(data, admin, Some(&shared)).await }
        };
        let reader = self.read_through.as_deref();
        let routed = route_with_read_through(model.as_deref(), reader, attempt)
            .map_err(|error| LlmApiFailure::from(RouteCallError { route_type, error }));
        let call_type = route_type
            .parse::<CallType>()
            .map_or(HookCallType::Unlisted(route_type), HookCallType::Known);
        let proxy_logging = &self.state.shared.proxy_logging;
        let during =
            during_call_hook(proxy_logging, held, call.key, call_type).map_err(LlmApiFailure::from);
        let ((), outcome) = try_join(Box::pin(during), Box::pin(routed)).await?;
        Ok(outcome)
    }
}

#[async_trait]
impl VectorFileProcessing for VectorFileProcessor {
    async fn process(&self, call: VectorFileCall<'_>) -> Result<VectorFileReply, LlmApiFailure> {
        let mut held = serde_json::to_value(&*call.data)
            .and_then(serde_json::from_value::<JsonMap>)
            .map_err(PipelineError::from)?;
        let attempted = Box::pin(self.attempt(&call, &mut held)).await;
        match attempted {
            Ok(reply) => Ok(reply),
            Err(failure) => {
                // _handle_llm_api_exception reads self.data, which every step replaced in place
                let written = serde_json::to_value(held)
                    .and_then(serde_json::from_value::<JsonObject>)
                    .map_err(PipelineError::from)?;
                let data = call.data;
                *data = written;
                Err(failure)
            }
        }
    }

    // _handle_llm_api_exception over the data, with the call id common_processing_pre_call_logic stamped on it
    async fn handle_exception(
        &self,
        failure: LlmApiFailure,
        data: &JsonObject,
        key: &UserAPIKeyAuth,
        settings: &ProcessorSettings,
    ) -> Response {
        let state = &self.state;
        let held = match serde_json::to_value(data).and_then(serde_json::from_value::<JsonMap>) {
            Ok(fields) => fields,
            Err(error) => {
                tracing::warn!(%error, "the failed call's data is not a JSON object");
                JsonMap::new()
            }
        };
        let call_id = held
            .get(CALL_ID)
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let sections = &state.config.sections;
        let call = FailureCall {
            key,
            data: held,
            call_id: call_id.as_deref(),
            model_id: None,
            version: settings.version.as_deref(),
            redactor: &state.executor.redactor,
            notices: &state.proxy_diagnostics.notices,
            timing: sections.detailed_timing,
            logging: None,
        };
        let answer = handle_llm_api_exception(failure, call, &state.shared.proxy_logging).await;
        answer.response(sections.error_body_call_id.include_call_id_in_error_body)
    }
}
