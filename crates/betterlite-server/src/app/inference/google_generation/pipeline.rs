use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json as ModelJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::TryFutureExt as _;
use futures_util::future::try_join;

use super::answers::{json_answer, stream_answer};
use super::direct::DirectCall;
use super::{GoogleGeneration, RouteKind};
use crate::api::genai_routes::ports::{GenerateContentCall, GenerationAnswer};
use crate::api::llm_api_exception::convert::{Raised, RouteCallError};
use crate::api::llm_api_exception::{
    FailureCall, LlmApiAnswer, LlmApiFailure, handle_llm_api_exception,
};
use crate::app::inference::router_routing::router_routing;
use crate::custom_headers::input::CustomHeadersError;
use crate::failure_hook::ports::RequestStatus;
use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use crate::proxy_logging::state::route_hooks::{during_call_hook, update_request_status};
use crate::server::ServerError;

pub(super) const VERSION: &str = env!("CARGO_PKG_VERSION");
const GENERATION_CONFIG: &str = "generationConfig";
const CONFIG: &str = "config";
const CALL_ID: &str = "litellm_call_id";

// What the pipeline itself can fail on, which LiteLLM would raise as a plain exception with no status
#[derive(Debug, thiserror::Error)]
pub(super) enum GenerationError {
    #[error("a JSON value the pipeline carries could not be converted: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    KeyFields(#[from] CustomHeadersError),
    #[error("the logging wiring could not start: {0}")]
    Wiring(#[source] Box<ServerError>),
}

impl From<GenerationError> for LlmApiFailure {
    fn from(error: GenerationError) -> Self {
        Self::from(Raised {
            status: None,
            message: error.to_string(),
        })
    }
}

// What _handle_llm_api_exception reads off the processor when a step fails: self.data as it stands, the call id and the logging object
pub(super) struct Held {
    pub(super) data: JsonMap,
    pub(super) call_id: Option<String>,
    // lent to DirectCall while the SDK call runs, and taken by the stream cleanup once the call answered
    pub(super) logging: Option<Arc<Mutex<Option<LoggingState>>>>,
}

impl GoogleGeneration {
    pub(super) async fn run(
        &self,
        call: &GenerateContentCall<'_, UserAPIKeyAuth>,
        kind: RouteKind,
    ) -> Result<GenerationAnswer, LlmApiAnswer> {
        let mut held = Held {
            data: JsonMap::new(),
            call_id: None,
            logging: None,
        };
        match Box::pin(self.attempt(call, kind, &mut held)).await {
            Ok(answer) => Ok(answer),
            Err(failure) => Err(Box::pin(self.failed(failure, call.key, held)).await),
        }
    }

    async fn attempt(
        &self,
        call: &GenerateContentCall<'_, UserAPIKeyAuth>,
        kind: RouteKind,
        held: &mut Held,
    ) -> Result<GenerationAnswer, LlmApiFailure> {
        let PreCallOutput { mut data, logging } = self.prepared(call, kind, held).await?;
        // route_request's Google GenAI preprocessing; a body with both keys keeps both
        if !data.contains_key(CONFIG)
            && let Some(config) = data.remove(GENERATION_CONFIG)
        {
            data.insert(CONFIG.to_owned(), config);
        }
        let call_id = logging.litellm_call_id.clone();
        let lent = Arc::new(Mutex::new(Some(logging)));
        held.data = data;
        held.call_id = Some(call_id.clone());
        held.logging = Some(Arc::clone(&lent));
        let outcome = Box::pin(self.call_steps(call.key, kind, held, lent)).await?;
        let proxy_logging = &self.state.shared.proxy_logging;
        update_request_status(proxy_logging, &call_id, RequestStatus::Success).await;
        match outcome {
            MessagesOutcome::Stream { source, hidden } => {
                Box::pin(stream_answer(self, call, held, source, hidden)).await
            }
            MessagesOutcome::Message { body, hidden } => {
                Box::pin(json_answer(self, call, held, body, hidden)).await
            }
        }
    }

    // the pre-call step over the decoded body; from here every step reads the data it hands back
    async fn prepared(
        &self,
        call: &GenerateContentCall<'_, UserAPIKeyAuth>,
        kind: RouteKind,
        held: &mut Held,
    ) -> Result<PreCallOutput, LlmApiFailure> {
        let body = serde_json::to_value(call.data)
            .and_then(serde_json::from_value::<JsonMap>)
            .map_err(GenerationError::from)?;
        let input = PreCallInput {
            data: body,
            request: call.request,
            key: call.key,
            route_type: kind.route,
            version: Some(VERSION),
            model: Some(call.model),
            skip_guardrails: false,
        };
        self.pre_call.pre_call(input).await.map_err(|error| {
            // common_processing_pre_call_logic stamps the call id before the hooks that can refuse
            held.call_id = error
                .data
                .get(CALL_ID)
                .and_then(JsonValue::as_str)
                .map(str::to_owned);
            held.data = error.data;
            LlmApiFailure::from(error.failure)
        })
    }

    // gather(during_call_hook, route_request) over self.data: the first failure ends both, and what the hook writes stays on the data
    async fn call_steps(
        &self,
        key: &UserAPIKeyAuth,
        kind: RouteKind,
        held: &mut Held,
        logging: Arc<Mutex<Option<LoggingState>>>,
    ) -> Result<MessagesOutcome, LlmApiFailure> {
        let route_type = <&'static str>::from(kind.route);
        let shared = &self.state.shared;
        // LiteLLM's llm_router is None until a router is installed
        let routing = shared.router_views.current().is_some().then(|| {
            router_routing(
                route_type,
                Arc::clone(&shared.router),
                Arc::clone(&self.generic),
            )
        });
        let steps = MessagesCallSteps::new(
            route_type,
            MessagesCallParts {
                dispatch: Arc::new(DirectCall {
                    sdk_call: Arc::clone(&self.sdk_call),
                    entry: kind.entry,
                    logging,
                }),
                routing,
                read_through: None,
                mock: self.state.config.sections.mock_testing_params,
                user_model: None,
            },
        );
        let routed = steps
            .call(held.data.clone(), auth_is_proxy_admin(key))
            .map_err(|error| LlmApiFailure::from(RouteCallError { route_type, error }));
        let call_type = HookCallType::Known(kind.call_type);
        let during = during_call_hook(&shared.proxy_logging, &mut held.data, key, call_type)
            .map_err(LlmApiFailure::from);
        let ((), outcome) = try_join(Box::pin(during), Box::pin(routed)).await?;
        Ok(outcome)
    }

    async fn failed(
        &self,
        failure: LlmApiFailure,
        key: &UserAPIKeyAuth,
        held: Held,
    ) -> LlmApiAnswer {
        let model_id = held.logging.as_ref().and_then(|lent| {
            lent.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .and_then(logged_model_id)
        });
        let call = FailureCall {
            key,
            data: held.data,
            call_id: held.call_id.as_deref(),
            model_id: model_id.as_deref(),
            version: Some(VERSION),
            redactor: &self.sdk_call.session.redactor,
            notices: &self.state.proxy_diagnostics.notices,
            timing: self.state.config.sections.detailed_timing,
            logging: None,
        };
        handle_llm_api_exception(failure, call, &self.state.shared.proxy_logging).await
    }
}

// maybe_get_model_id's logging object read: litellm_params at model_info, then at metadata.model_info
pub(super) fn logged_model_id(logging: &LoggingState) -> Option<String> {
    let params = &logging.litellm_params;
    if let Some(id) = info_id(params.get("model_info")) {
        return Some(id);
    }
    let Some(ModelJson::Object(metadata)) = params.get("metadata") else {
        return None;
    };
    info_id(metadata.get("model_info"))
}

fn info_id(info: Option<&ModelJson>) -> Option<String> {
    let Some(ModelJson::Object(fields)) = info else {
        return None;
    };
    let Some(ModelJson::Text(id)) = fields.get("id") else {
        return None;
    };
    (!id.is_empty()).then(|| id.clone())
}
