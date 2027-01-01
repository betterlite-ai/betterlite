mod tests;

use std::mem;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_redact::secret::Redactor;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, IdSource as _, WrapperClock as _};
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_container::stack::init;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;

use super::error::SkillCallError;
use super::{Blobs, SkillArgs, SkillCalls, SkillResult};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::CallExecutors;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::upload_handoff::UploadHandoff;
use crate::state::ServerState;

const HIDDEN_PARAMS: &str = "_hidden_params";
// where a create's uploaded files wait in the handoff while the router walks its attempts
pub(crate) const BLOBS_KEY: &str = "_litellm_skill_blobs";

#[derive(Clone, Copy)]
enum Operation {
    Create,
    List,
    Get,
    Delete,
}

const OPERATIONS: [(&str, Operation); 4] = [
    ("acreate_skill", Operation::Create),
    ("alist_skills", Operation::List),
    ("aget_skill", Operation::Get),
    ("adelete_skill", Operation::Delete),
];

struct Parts {
    calls: SkillCalls,
    metadata: AttemptMetadata,
    runtime: Runtime,
    redactor: Arc<Redactor>,
    uploads: Arc<UploadHandoff<Blobs>>,
}

struct SkillExecutor {
    operation: Operation,
    parts: Arc<Parts>,
}

pub(crate) fn skill_executors(
    state: &Arc<ServerState>,
    uploads: &Arc<UploadHandoff<Blobs>>,
) -> Result<CallExecutors, RouterCallsError> {
    let parts = Arc::new(Parts {
        calls: SkillCalls::new(state),
        metadata: router_metadata(state)?,
        runtime: Runtime {
            start: Instant::now(),
        },
        redactor: Arc::clone(&state.redactor),
        uploads: Arc::clone(uploads),
    });
    Ok(OPERATIONS
        .into_iter()
        .map(|(name, operation)| {
            let executor: Arc<dyn GenericCallExecutor> = Arc::new(SkillExecutor {
                operation,
                parts: Arc::clone(&parts),
            });
            (name.to_owned(), executor)
        })
        .collect())
}

// the logging object function_setup builds when the call was passed none, which holds the handle's place while the call runs
pub(crate) fn blank(
    runtime: &Runtime,
    redactor: &Redactor,
    call_type: &str,
    call_id: Option<&str>,
) -> Result<LoggingState, GenericError> {
    let logged = init(call_type, call_id, runtime, runtime);
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        logged,
        setup,
        redactor,
        || runtime.next_call_id(),
        || runtime.monotonic(),
    )
    .map_err(|error| GenericError::from(plain_error(&error.to_string())))
}

pub(crate) fn swapped(
    handle: &LoggingHandle,
    state: LoggingState,
) -> Result<LoggingState, GenericError> {
    let mut held = handle
        .state
        .lock()
        .map_err(|poisoned| GenericError::from(plain_error(&poisoned.to_string())))?;
    Ok(mem::replace(&mut *held, state))
}

// the provider's exception with its class, so a class-specific retry policy applies, and the headers it answered with
fn failed(error: SkillCallError) -> GenericError {
    let headers: ResponseHeaders = error.headers.into_iter().collect();
    let failure = GenericError::from(error.class);
    if headers.0.is_empty() {
        return failure;
    }
    failure.with_response_headers(headers)
}

// the model name header only names a deployment the router picked
fn hidden_params(args: &SkillArgs) -> HiddenParams {
    let mut hidden = HiddenParams::new();
    if let Some(id) = model_info_id(args) {
        hidden.insert("model_id".to_owned(), Json::Text(id.to_owned()));
        if let Some(model) = args.get("model") {
            let extra = HiddenParams::from([("x-litellm-model-name".to_owned(), model.clone())]);
            hidden.insert("additional_headers".to_owned(), Json::Object(extra));
        }
    }
    if let Some(base) = args.get("api_base") {
        hidden.insert("api_base".to_owned(), base.clone());
    }
    hidden
}

impl SkillExecutor {
    fn blobs(&self, args: &mut SkillArgs) -> Result<Blobs, GenericError> {
        let Some(Json::Text(key)) = args.shift_remove(BLOBS_KEY) else {
            return Ok(Blobs::new());
        };
        let held = self.parts.uploads.get(&key)?;
        Ok(Blobs::clone(&held))
    }

    // the provider call runs on the handle's state; nothing fails between the two swaps
    async fn logged(
        &self,
        request: &GenericRequest,
        args: SkillArgs,
        blobs: Blobs,
    ) -> Result<SkillResult, GenericError> {
        let parts = &self.parts;
        let call_id = request
            .args
            .get("litellm_call_id")
            .and_then(Json::optional_str);
        let mut logging = blank(&parts.runtime, &parts.redactor, &request.call_type, call_id)?;
        if let Some(handle) = &request.logging {
            logging = swapped(handle, logging)?;
        }
        let reply = self.run(args, &mut logging, blobs).await;
        if let Some(handle) = &request.logging {
            let _placeholder = swapped(handle, logging)?;
        }
        Ok(reply)
    }

    async fn run(&self, args: SkillArgs, log: &mut LoggingState, blobs: Blobs) -> SkillResult {
        let calls = &self.parts.calls;
        match self.operation {
            Operation::Create => calls.create(args, log, blobs).await,
            Operation::List => calls.list(args, log).await,
            Operation::Get => calls.get(args, log).await,
            Operation::Delete => calls.delete(args, log).await,
        }
    }
}

#[async_trait]
impl GenericCallExecutor for SkillExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let parts = &self.parts;
        let start = parts.runtime.now();
        let mut args = request.args.clone();
        let blobs = self.blobs(&mut args)?;
        let reply = self.logged(&request, args, blobs).await?;
        let mut body = reply.map_err(failed)?;
        if let Json::Object(fields) = &mut body {
            let hidden = hidden_params(&request.args);
            fields.insert(HIDDEN_PARAMS.to_owned(), Json::Object(hidden));
        }
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: &request.call_type,
            model: request.args.get("model").and_then(Json::optional_str),
            request: &request.args,
            times: CallTimes {
                start,
                end: parts.runtime.now(),
            },
            answer: None,
        };
        update_answer(&parts.metadata, &mut body, update).await;
        Ok(GenericOutcome::Json(body))
    }
}
