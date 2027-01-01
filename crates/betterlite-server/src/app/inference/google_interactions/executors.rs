use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock as _};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;

use super::calls::{InteractionCalls, SetupError};
use super::lend::{Lend, fresh_logging, text};
use super::stream::{Answer, InteractionStream, framed};
use crate::api::interaction_routes::processing::Operation;
use crate::app::inference::attempt_logging::record_attempt;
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
    state: Arc<ServerState>,
    metadata: Arc<AttemptMetadata>,
    runtime: Arc<SdkRuntime>,
}

// the calls are built once: the executors, the direct branch and the polls map of background interactions all hold this instance
pub(crate) fn interaction_executors(
    state: &Arc<ServerState>,
    executors: &mut CallExecutors,
) -> Result<Arc<InteractionCalls<InteractionRelease>>, RouterCallsError> {
    let built =
        InteractionCalls::new(state, interaction_release(&state.shared)).map_err(|error| {
            match error {
                SetupError::Logging(source) => RouterCallsError::Logging(source),
                SetupError::Tls(source) => RouterCallsError::Agents(source),
            }
        })?;
    let calls = Arc::new(built);
    let metadata = Arc::new(router_metadata(state)?);
    let runtime = Arc::new(SdkRuntime {
        start: Instant::now(),
    });
    executors.extend(CALLS.into_iter().map(|(name, operation)| {
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(Executor {
            operation,
            name,
            calls: Arc::clone(&calls),
            state: Arc::clone(state),
            metadata: Arc::clone(&metadata),
            runtime: Arc::clone(&runtime),
        });
        (name.to_owned(), executor)
    }));
    Ok(calls)
}

#[async_trait]
impl GenericCallExecutor for Executor {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.runtime.now();
        let handle = request.logging.clone();
        // the attempt's deployment reaches the request's object before the call lends it out, and again after, when a create left a stand-in
        if let Some(held) = &handle {
            record_attempt(held, &request.args).map_err(|error| GenericError::from(error.class))?;
        }
        let fresh = fresh_logging(&self.state, &request.call_type, &request.args)?;
        let lend = match &handle {
            Some(held) => Lend::Slot {
                slot: &held.state,
                stand_in: fresh,
            },
            None => Lend::Fresh(fresh),
        };
        let data: Object = converted(request.args.clone())?;
        let answer = Box::pin(self.calls.call(self.operation, data, lend, request.caller))
            .await
            .map_err(|failure| {
                let error = GenericError::from(failure.class());
                match failure.response_headers() {
                    Some(headers) => error.with_response_headers(headers),
                    None => error,
                }
            })?;
        let mut body = match answer {
            Answer::Json { body, hidden } => {
                let mut fields: RequestMap = converted(body)?;
                fields.insert(HIDDEN_PARAMS.to_owned(), converted(hidden)?);
                Json::Object(fields)
            }
            Answer::Stream {
                items,
                hidden,
                class,
            } => {
                let source = SourceStream {
                    items: framed(items),
                    hidden: converted(hidden)?,
                };
                return Ok(GenericOutcome::Stream(Box::new(InteractionStream {
                    source,
                    class,
                })));
            }
        };
        if let Some(held) = &handle {
            record_attempt(held, &request.args).map_err(|error| GenericError::from(error.class))?;
        }
        request.args.shift_remove("api_key");
        let update = MetadataUpdate {
            logging: handle.as_ref(),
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
