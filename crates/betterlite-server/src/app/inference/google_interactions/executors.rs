use crate::app::inference::google_interactions::headers::response_headers;
mod tests;

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock as _};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, error::GenericError,
};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use chrono::{DateTime, FixedOffset};
use futures_util::{StreamExt as _, TryStreamExt as _};

use super::SharedCalls;
use super::calls::InteractionCalls;
use super::lend::{Lend, fresh_logging, text};
use super::stream::{InteractionStream, framed};
use crate::api::interaction_routes::Operation;
use crate::api::interaction_routes::reply::Answer;
use crate::api::interaction_routes::resources;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::google_sdk_call::executors::SourceStream;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::{CallExecutors, error::RouterCallsError};
use crate::app::spend::budget::interaction_release;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

const HIDDEN_PARAMS: &str = "_hidden_params";

const CALLS: [(&str, Operation); 4] = [
    ("acreate_interaction", Operation::Create),
    ("aget_interaction", Operation::Get),
    ("adelete_interaction", Operation::Delete),
    ("acancel_interaction", Operation::Cancel),
];

struct Executor {
    operation: Operation,
    name: &'static str,
    calls: SharedCalls,
    metadata: Arc<AttemptMetadata>,
    runtime: Arc<SdkRuntime>,
}

pub(crate) fn interaction_executors(
    state: &Arc<ServerState>,
    executors: &mut CallExecutors,
    failure: &Arc<FailureExit>,
) -> Result<SharedCalls, RouterCallsError> {
    let shared = &state.shared;
    let calls = Arc::new(InteractionCalls {
        resources: resources(state)?,
        rows: Arc::new(RowInputs::new(
            &state.config,
            shared.environment.clone(),
            Arc::clone(&shared.model_cost),
            Arc::clone(state.embedding_runtimes().azure),
        )),
        release: interaction_release(shared),
        failure: Arc::clone(failure),
    });
    let metadata = Arc::new(router_metadata(state)?);
    let runtime = Arc::new(SdkRuntime {
        start: Instant::now(),
    });
    executors.extend(CALLS.into_iter().map(|(name, operation)| {
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(Executor {
            operation,
            name,
            calls: Arc::clone(&calls),
            metadata: Arc::clone(&metadata),
            runtime: Arc::clone(&runtime),
        });
        (name.to_owned(), executor)
    }));
    Ok(calls)
}

#[async_trait]
impl GenericCallExecutor for Executor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.runtime.now();
        let server = &self.calls.resources.server;
        let stand_in = fresh_logging(server, &request.call_type, &request.args)?;
        let lend = Lend {
            slot: request.logging.as_ref().map(|held| held.state.as_ref()),
            stand_in,
        };
        let data: Object = converted(request.args.clone())?;
        let answer = Box::pin(self.calls.call(self.operation, data, lend, request.caller))
            .await
            .map_err(|failure| {
                let error = GenericError::from(failure.class());
                match response_headers(&failure) {
                    Some(headers) => error.with_response_headers(headers),
                    None => error,
                }
            })?;
        match answer {
            Answer::Json { body, hidden } => {
                let call = (request.logging.as_ref(), request.args, start);
                self.json(body, hidden, call).await
            }
            Answer::Stream {
                items,
                hidden,
                class,
            } => {
                let source = SourceStream {
                    items: items.map_ok(framed).boxed(),
                    hidden: converted(hidden)?,
                };
                Ok(GenericOutcome::Stream(Box::new(InteractionStream {
                    source,
                    class,
                })))
            }
        }
    }
}

impl Executor {
    async fn json(
        &self,
        body: Object,
        hidden: Object,
        (handle, mut args, start): (Option<&LoggingHandle>, RequestMap, DateTime<FixedOffset>),
    ) -> Result<GenericOutcome, GenericError> {
        let mut fields: RequestMap = converted(body)?;
        fields.insert(HIDDEN_PARAMS.to_owned(), converted(hidden)?);
        let mut answer = Json::Object(fields);
        args.shift_remove("api_key");
        let update = MetadataUpdate {
            logging: handle,
            call_type: self.name,
            model: text(&args, "model"),
            request: &args,
            times: CallTimes {
                start,
                end: self.runtime.now(),
            },
            answer: None,
        };
        update_answer(self.metadata.as_ref(), &mut answer, update).await;
        Ok(GenericOutcome::Json(answer))
    }
}
