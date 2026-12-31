use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_context::call_context::{CallContext as DispatchContext, CallInputs};
use betterlite_core::api::responses_stream_primitives::decode::JsonShape as _;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::operation::moderation::{
    ModerationCall, ModerationCallInput, ModerationFailure, ModerationRequest as DispatchRequest,
    ModerationResult, route_error,
};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::moderation_execution::send;
use betterlite_openai::moderation_request::{ModerationInput, ModerationRequest};
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::ports::WrapperClock as _;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use indexmap::IndexMap;
use uuid::Uuid;

use super::{Answered, ApiFailure, ExecutorParts, failed};
use crate::app::inference::google_sdk_call::converted;
use crate::state::ServerState;

// router.py's amoderation = factory_function(litellm.amoderation, call_type="moderation")
const MODERATION: &str = "moderation";

struct ModerationExecutor {
    calls: Arc<ModerationCalls>,
    parts: Arc<ExecutorParts>,
}

// litellm.amoderation's OpenAI call behind the dispatch port
struct ModerationCalls {
    executor: Arc<ChatExecutor>,
}

pub(super) fn executor(
    state: &ServerState,
    parts: Arc<ExecutorParts>,
) -> (String, Arc<dyn GenericCallExecutor>) {
    let calls = Arc::new(ModerationCalls {
        executor: Arc::clone(&state.executor),
    });
    let executor: Arc<dyn GenericCallExecutor> = Arc::new(ModerationExecutor { calls, parts });
    (MODERATION.to_owned(), executor)
}

#[async_trait]
impl GenericCallExecutor for ModerationExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.parts.runtime.now();
        let args = &request.args;
        let deployment = self.parts.deployment(args)?;
        let input: ModerationInput = converted(args.get("input")).map_err(GenericError::from)?;
        let model = args.get("model").and_then(Json::optional_str);
        // openai_client.moderations.create(input=input, model=model) sends no other field
        let moderation = ModerationRequest {
            model: model.map(str::to_owned),
            input,
            passthrough: IndexMap::new(),
        };
        let call_id = args
            .get("litellm_call_id")
            .and_then(Json::optional_str)
            .unwrap_or_default();
        let result = execute(&self.calls, moderation, &deployment, call_id)
            .await
            .map_err(|failure| failed(ApiFailure::from(failure)))?;
        let answer = Answered {
            request: &request,
            deployment: &deployment,
            body: converted(&result.response).map_err(GenericError::from)?,
            start,
        };
        Ok(self.parts.answered(answer).await)
    }
}

#[async_trait]
impl ModerationCall for ModerationCalls {
    async fn moderate(
        &self,
        call: ModerationCallInput<'_>,
    ) -> Result<ModerationResult, ModerationFailure> {
        send(&self.executor, &call.deployment, call.request)
            .await
            .map(|outcome| ModerationResult {
                response: outcome.response,
                upstream_headers: outcome.upstream.headers,
                upstream_time: outcome.upstream_time,
            })
            .map_err(|error| route_error(&error, &self.executor.redactor))
    }
}

// the provider call on the deployment the router served, through the dispatch port with that one deployment
async fn execute(
    calls: &Arc<ModerationCalls>,
    request: ModerationRequest,
    deployment: &ChatDeployment,
    call_id: &str,
) -> Result<ModerationResult, ModerationFailure> {
    let held: Arc<ModerationCalls> = Arc::clone(calls);
    let moderate: Arc<dyn ModerationCall> = held;
    let redactor = &calls.executor.redactor;
    let dispatch = Arc::new(Dispatch::new(
        vec![deployment.clone()],
        Arc::new(NoRules),
        Arc::new(TracingCallLog),
    ));
    let operation = Operation::Moderation(DispatchRequest {
        call_id: call_id.to_owned(),
        model_id: deployment.model_id.clone(),
        request: Box::new(request),
        dispatch: Arc::clone(&dispatch),
        calls: moderate,
    });
    let context = DispatchContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    let result = dispatch
        .execute(operation, &context)
        .await
        .map_err(|error| dispatch_failure(error, redactor))?;
    let CallResult::Moderation(answer) = result else {
        return Err(dispatch_failure(
            DispatchError::NotBuilt {
                entry: "moderation",
            },
            redactor,
        ));
    };
    Ok(answer)
}

fn dispatch_failure(error: DispatchError, redactor: &Redactor) -> ModerationFailure {
    match error {
        DispatchError::MissingDeployment { model_id } => ModerationFailure {
            status: 400,
            error_type: Some(String::from("invalid_request_error")),
            param: None,
            code: None,
            message: format!("no model_list entry serves the model {model_id}"),
        },
        DispatchError::Rejected {
            status,
            error_type,
            param,
            code,
            message,
        } => ModerationFailure {
            status,
            error_type: (!error_type.is_empty()).then_some(error_type),
            param,
            code: Some(code),
            message,
        },
        DispatchError::Native { status, source } => ModerationFailure {
            status,
            error_type: Some(openai_error_type_for(status).to_owned()),
            param: None,
            code: Some(status.to_string()),
            message: source.to_string(),
        },
        DispatchError::DeadlineExpired { .. } => {
            ModerationFailure::plain(408, None, "the moderation call passed its deadline")
        }
        other @ (DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. }
        | DispatchError::Rules { .. }
        | DispatchError::Chat { .. }
        | DispatchError::Embedding { .. }) => ModerationFailure::plain(
            500,
            Some("internal_server_error"),
            &redactor.redact_internal_details(&other.to_string()),
        ),
    }
}

impl From<ModerationFailure> for ApiFailure {
    fn from(failure: ModerationFailure) -> Self {
        Self {
            status: failure.status,
            message: failure.message,
            error_type: failure.error_type,
            param: failure.param,
            code: failure.code,
            headers: None,
        }
    }
}
