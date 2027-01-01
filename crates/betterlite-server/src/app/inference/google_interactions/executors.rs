mod tests;

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, IdSource as _, WrapperClock as _};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use indexmap::IndexMap;

use super::calls::{Failure, InteractionCalls, SetupError};
use super::stream::Answer;
use crate::api::interaction_routes::processing::Operation;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::google_sdk_call::executors::SourceStream;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::CallExecutors;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::spend::budget::{InteractionRelease, interaction_release};
use crate::state::ServerState;

const HIDDEN_PARAMS: &str = "_hidden_params";

const CALLS: [(&str, Operation); 4] = [
    ("acreate_interaction", Operation::Create),
    ("aget_interaction", Operation::Get),
    ("adelete_interaction", Operation::Delete),
    ("acancel_interaction", Operation::Cancel),
];

// factory_function's four interaction call types, with the SDK calls the direct branch makes as their callables
struct Executor {
    operation: Operation,
    name: &'static str,
    calls: Arc<InteractionCalls<InteractionRelease>>,
    release: InteractionRelease,
    state: Arc<ServerState>,
    metadata: Arc<AttemptMetadata>,
    runtime: Arc<SdkRuntime>,
}

// one instance holds the polls map, so every one of the four executors answers from the same set of background interactions
pub(crate) fn interaction_executors(
    state: &Arc<ServerState>,
) -> Result<CallExecutors, RouterCallsError> {
    let built = InteractionCalls::new(state).map_err(|error| match error {
        SetupError::Logging(source) => RouterCallsError::Logging(source),
        SetupError::Tls(source) => RouterCallsError::Agents(source),
    })?;
    let calls = Arc::new(built);
    let release = interaction_release(&state.shared);
    let metadata = Arc::new(router_metadata(state)?);
    let runtime = Arc::new(SdkRuntime {
        start: Instant::now(),
    });
    Ok(CALLS
        .into_iter()
        .map(|(name, operation)| {
            let executor: Arc<dyn GenericCallExecutor> = Arc::new(Executor {
                operation,
                name,
                calls: Arc::clone(&calls),
                release: release.clone(),
                state: Arc::clone(state),
                metadata: Arc::clone(&metadata),
                runtime: Arc::clone(&runtime),
            });
            (name.to_owned(), executor)
        })
        .collect())
}

fn text(args: &RequestMap, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Json::Text(value)) => Some(value.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

// a provider failure keeps its class, which carries the response headers the answer may send
fn raised(failure: &Failure) -> GenericError {
    GenericError::from(failure.class())
}

impl Executor {
    // function_setup's logging object for a call whose kwargs carry none: the request's call id and litellm_metadata, with the router's attempt holding its own
    fn logging(&self, request: &GenericRequest) -> Result<LoggingState, ErrorClass> {
        let args = &request.args;
        let mut litellm_params = IndexMap::new();
        if let Some(metadata) = args.get("litellm_metadata") {
            litellm_params.insert("metadata".to_owned(), metadata.clone());
        }
        let init = LoggingInit {
            model: text(args, "model").unwrap_or_default(),
            call_type: request.call_type.clone(),
            start_time: self.runtime.now(),
            litellm_call_id: text(args, "litellm_call_id")
                .unwrap_or_else(|| self.runtime.next_call_id()),
            function_id: String::new(),
            messages: None,
            stream: Some(matches!(args.get("stream"), Some(Json::Bool(true)))),
            litellm_trace_id: text(args, "litellm_trace_id"),
            kwargs: args.clone(),
            litellm_params,
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        };
        let mut correlation = CorrelationContext::default();
        let setup = CorrelationSetup {
            context: &mut correlation,
            settings: CorrelationSettings::default(),
        };
        LoggingState::new(
            init,
            setup,
            &self.state.executor.redactor,
            || self.runtime.next_call_id(),
            || self.runtime.monotonic(),
        )
        .map_err(|error| plain_error(&error.to_string()))
    }
}

#[async_trait]
impl GenericCallExecutor for Executor {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.runtime.now();
        let logging = self.logging(&request)?;
        let data: Object = converted(request.args.clone())?;
        let answer = Box::pin(
            self.calls
                .call(self.operation, data, logging, self.release.clone()),
        )
        .await
        .map_err(|failure| raised(&failure))?;
        let mut body = match answer {
            Answer::Json { body, hidden } => {
                let mut fields: RequestMap = converted(body)?;
                fields.insert(HIDDEN_PARAMS.to_owned(), converted(hidden)?);
                Json::Object(fields)
            }
            Answer::Stream { items, hidden } => {
                let source = SourceStream {
                    items,
                    hidden: converted(hidden)?,
                };
                return Ok(GenericOutcome::Stream(Box::new(source)));
            }
        };
        request.args.shift_remove("api_key");
        let update = MetadataUpdate {
            logging: request.logging.as_ref(),
            call_type: self.name,
            model: text(&request.args, "model").as_deref(),
            request: &request.args,
            times: CallTimes {
                start,
                end: self.runtime.now(),
            },
            answer: None,
        };
        update_answer(self.metadata.as_ref(), &mut body, update).await;
        Ok(GenericOutcome::Json(body))
    }
}
