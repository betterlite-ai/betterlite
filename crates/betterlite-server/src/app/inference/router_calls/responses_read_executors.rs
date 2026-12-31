mod moderation;
pub(crate) mod route;

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_core::api::responses_stream_primitives::decode::JsonShape as _;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, IdSource as _, WrapperClock as _};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;

use super::error::RouterCallsError;
use super::{CallExecutors, chat_target};
use crate::api::responses_read_routes::processor::{
    ProviderBody, ProviderCalls, ProviderFailure, ProviderOperation, ProviderRequest,
};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::completion_target::targets::{DeploymentPick as _, resolve_deployment};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_completion::RouterSeam;
use crate::app::inference::router_completion::chat_target::ChatTarget;
use crate::app::inference::router_routing::failure::wire_text;
use crate::state::ServerState;

const HIDDEN_PARAMS: &str = "_hidden_params";

// router.py's aget_responses, adelete_responses, acancel_responses and alist_input_items factory functions, then moderation's
pub(crate) fn responses_read_executors(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
) -> Result<CallExecutors, RouterCallsError> {
    let parts = Arc::new(ExecutorParts {
        target: chat_target(state, seam),
        metadata: router_metadata(state)?,
        runtime: SdkRuntime {
            start: Instant::now(),
        },
        redactor: Arc::clone(&state.redactor),
    });
    let reads = Arc::new(ProviderCalls::new(state));
    let mut executors: CallExecutors = ProviderOperation::ALL
        .into_iter()
        .map(|operation| {
            let executor: Arc<dyn GenericCallExecutor> = Arc::new(ReadExecutor {
                operation,
                reads: Arc::clone(&reads),
                parts: Arc::clone(&parts),
            });
            let name = <&'static str>::from(operation.route_type());
            (name.to_owned(), executor)
        })
        .collect();
    executors.push(moderation::executor(state, parts));
    Ok(executors)
}

// what every by-id and moderation executor shares: the deployment picker, update_response_metadata and the clock
struct ExecutorParts {
    target: ChatTarget,
    metadata: AttemptMetadata,
    runtime: SdkRuntime,
    redactor: Arc<Redactor>,
}

// the answer before update_response_metadata, with the deployment that served it
struct Answered<'call> {
    request: &'call GenericRequest,
    deployment: &'call ChatDeployment,
    body: Json,
    start: DateTime<FixedOffset>,
}

impl ExecutorParts {
    // the routed attempt's model_list row, or the model the call names when no model_list entry served it
    fn deployment(&self, args: &RequestMap) -> Result<ChatDeployment, GenericError> {
        let picked = if matches!(args.get("model_info"), Some(Json::Object(_))) {
            self.target.pick(args)
        } else {
            resolve_deployment(self.target.client(), args)
        };
        picked.map_err(|error| GenericError::from(error.class))
    }

    // function_setup's logging object, since the router's call type table hands an executor none
    fn logging(&self, request: &GenericRequest) -> Result<LoggingState, GenericError> {
        let args = &request.args;
        let mut correlation = CorrelationContext::default();
        let setup = CorrelationSetup {
            context: &mut correlation,
            settings: CorrelationSettings::default(),
        };
        let init = LoggingInit {
            model: args
                .get("model")
                .and_then(Json::optional_str)
                .unwrap_or_default()
                .to_owned(),
            call_type: request.call_type.clone(),
            start_time: self.runtime.now(),
            litellm_call_id: args
                .get("litellm_call_id")
                .and_then(Json::optional_str)
                .map_or_else(|| self.runtime.next_call_id(), str::to_owned),
            function_id: String::new(),
            messages: None,
            stream: None,
            litellm_trace_id: args
                .get("litellm_trace_id")
                .and_then(Json::optional_str)
                .map(str::to_owned),
            kwargs: args.clone(),
            litellm_params: IndexMap::new(),
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        };
        LoggingState::new(
            init,
            setup,
            &self.redactor,
            || self.runtime.next_call_id(),
            || self.runtime.monotonic(),
        )
        .map_err(|error| GenericError::from(plain_error(&error.to_string())))
    }

    // update_response_metadata over the answer, whose _hidden_params name the deployment that served it
    async fn answered(&self, answer: Answered<'_>) -> GenericOutcome {
        let Answered {
            request,
            deployment,
            mut body,
            start,
        } = answer;
        if let Json::Object(fields) = &mut body {
            let mut hidden = JsonObject::new();
            hidden.insert(
                String::from("model_id"),
                Json::Text(deployment.model_id.clone()),
            );
            hidden.insert(
                String::from("api_base"),
                Json::Text(deployment.api_base.clone()),
            );
            fields.insert(String::from(HIDDEN_PARAMS), Json::Object(hidden));
        }
        let update = MetadataUpdate {
            logging: None,
            call_type: &request.call_type,
            model: request.args.get("model").and_then(Json::optional_str),
            request: &request.args,
            times: CallTimes {
                start,
                end: self.runtime.now(),
            },
            answer: None,
        };
        update_answer(&self.metadata, &mut body, update).await;
        GenericOutcome::Json(body)
    }
}

struct ReadExecutor {
    operation: ProviderOperation,
    reads: Arc<ProviderCalls>,
    parts: Arc<ExecutorParts>,
}

#[async_trait]
impl GenericCallExecutor for ReadExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.parts.runtime.now();
        let deployment = self.parts.deployment(&request.args)?;
        let provider = ProviderRequest {
            operation: self.operation,
            data: converted::<_, JsonMap>(&request.args).map_err(GenericError::from)?,
            logging: self.parts.logging(&request)?,
        };
        let reply = self.reads.call(provider, &deployment).await;
        let body = match reply.map_err(|failure| failed(ApiFailure::from(*failure)))? {
            ProviderBody::Response(response) => converted(&*response),
            ProviderBody::Delete(result) => converted(&result),
            ProviderBody::InputItems(items) => Ok(items),
        };
        let answer = Answered {
            request: &request,
            deployment: &deployment,
            body: body.map_err(GenericError::from)?,
            start,
        };
        Ok(self.parts.answered(answer).await)
    }
}

// the provider's exception as openai.APIError carries it: the status and the body's type, param and code
struct ApiFailure {
    status: u16,
    message: String,
    error_type: Option<String>,
    param: Option<String>,
    code: Option<String>,
    headers: Option<Box<ResponseHeaders>>,
}

impl From<ProviderFailure> for ApiFailure {
    fn from(failure: ProviderFailure) -> Self {
        Self {
            status: failure.status,
            message: failure.message,
            error_type: wire_text(failure.error_type),
            param: wire_text(failure.param),
            code: wire_text(failure.code),
            headers: failure.headers,
        }
    }
}

fn failed(failure: ApiFailure) -> GenericError {
    let class = ErrorClass::Api(Box::new(ApiDetails {
        context: ErrorContext {
            message: failure.message,
            model: None,
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: failure.error_type,
            body_param: failure.param,
            body_code: failure.code,
        },
        status: failure.status,
    }));
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(class),
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: failure.headers,
    }))
}
