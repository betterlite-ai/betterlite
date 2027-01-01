mod moderation;
pub(crate) mod route;

use std::mem;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_core::api::responses_stream_primitives::decode::JsonShape as _;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, IdSource as _, WrapperClock as _};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_container::stack::init;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use chrono::{DateTime, FixedOffset};

use super::error::RouterCallsError;
use super::{CallExecutors, chat_target};
use crate::api::responses_read_routes::processor::calls::{ProviderCallFailure, ProviderCalls};
use crate::api::responses_read_routes::processor::{
    ProviderBody, ProviderOperation, ProviderRequest,
};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::completion_target::targets::{DeploymentPick as _, resolve_deployment};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_completion::RouterSeam;
use crate::app::inference::router_completion::chat_target::ChatTarget;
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

struct ExecutorParts {
    target: ChatTarget,
    metadata: AttemptMetadata,
    runtime: SdkRuntime,
    redactor: Arc<Redactor>,
}

struct Answered<'call> {
    request: &'call GenericRequest,
    deployment: &'call ChatDeployment,
    body: Json,
    additional_headers: AdditionalHeaders,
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

    // the logging object function_setup builds when the call was passed none
    fn logging(&self, request: &GenericRequest) -> Result<LoggingState, GenericError> {
        let args = &request.args;
        let call_id = args.get("litellm_call_id").and_then(Json::optional_str);
        let mut logged = init(&request.call_type, call_id, &self.runtime, &self.runtime);
        args.get("model")
            .and_then(Json::optional_str)
            .unwrap_or_default()
            .clone_into(&mut logged.model);
        logged.litellm_trace_id = args
            .get("litellm_trace_id")
            .and_then(Json::optional_str)
            .map(str::to_owned);
        logged.kwargs.clone_from(args);
        let mut correlation = CorrelationContext::default();
        let setup = CorrelationSetup {
            context: &mut correlation,
            settings: CorrelationSettings::default(),
        };
        LoggingState::new(
            logged,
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
            additional_headers,
            start,
        } = answer;
        if let Json::Object(fields) = &mut body {
            let hidden = hidden_params(request, deployment, additional_headers);
            fields.insert(String::from(HIDDEN_PARAMS), Json::Object(hidden));
        }
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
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

fn hidden_params(
    request: &GenericRequest,
    deployment: &ChatDeployment,
    additional_headers: AdditionalHeaders,
) -> JsonObject {
    let mut hidden = JsonObject::new();
    // response_metadata reads model_id from the router's model_info only, so a call no deployment served has none
    if let Some(Json::Object(info)) = request.args.get("model_info")
        && let Some(id) = info.get("id")
    {
        hidden.insert(String::from("model_id"), id.clone());
    }
    if !additional_headers.is_empty() {
        hidden.insert(
            String::from("additional_headers"),
            Json::Object(additional_headers),
        );
    }
    hidden.insert(
        String::from("api_base"),
        Json::Text(deployment.api_base.clone()),
    );
    hidden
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
        let data = converted::<_, JsonMap>(&request.args).map_err(GenericError::from)?;
        // function_setup reuses a passed litellm_logging_obj, so the provider call runs on the handle's state
        let mut lease = leased(request.logging.as_ref(), self.parts.logging(&request)?)?;
        let provider = ProviderRequest {
            operation: self.operation,
            data,
            logging: &mut lease.state,
            litellm_metadata: match request.args.get("litellm_metadata") {
                Some(Json::Object(metadata)) => Some(metadata.clone()),
                Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
                )
                | None => None,
            },
        };
        let reply = self.reads.call(provider, &deployment).await;
        drop(lease);
        let (body, additional_headers) = reply.map_err(|failure| failed(*failure))?;
        let converted_body = match body {
            ProviderBody::Response(response) => converted(&*response),
            ProviderBody::Delete(result) => converted(&result),
            ProviderBody::InputItems(items) => Ok(items),
        };
        let answer = Answered {
            request: &request,
            deployment: &deployment,
            body: converted_body.map_err(GenericError::from)?,
            additional_headers,
            start,
        };
        Ok(self.parts.answered(answer).await)
    }
}

// the handle's own state while the provider call borrows it; dropping the lease puts it back, a cancelled call's included
struct Lease<'handle> {
    handle: Option<&'handle LoggingHandle>,
    state: LoggingState,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle {
            let mut held = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            mem::swap(&mut *held, &mut self.state);
        }
    }
}

// the handle keeps the fresh state while its own is lent out; a call without a handle runs on the fresh one
fn leased(handle: Option<&LoggingHandle>, fresh: LoggingState) -> Result<Lease<'_>, GenericError> {
    let Some(lent) = handle else {
        return Ok(Lease {
            handle,
            state: fresh,
        });
    };
    let mut held = lent
        .state
        .lock()
        .map_err(|poisoned| GenericError::from(plain_error(&poisoned.to_string())))?;
    let state = mem::replace(&mut *held, fresh);
    drop(held);
    Ok(Lease { handle, state })
}

// the router sees the provider's exception with its class, so a class-specific retry policy applies
fn failed(failure: ProviderCallFailure) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(failure.class),
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: failure.headers,
    }))
}
