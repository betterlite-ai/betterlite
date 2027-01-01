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

use super::calls::{InteractionCalls, SetupError};
use super::lend::{Lend, fresh_logging, text};
use super::stream::{Answer, InteractionStream, framed};
use crate::api::interaction_routes::processing::Operation;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::google_sdk_call::executors::SourceStream;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_calls::{CallExecutors, error::RouterCallsError};
use crate::app::spend::budget::{InteractionRelease, interaction_release};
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
    calls: Arc<InteractionCalls<InteractionRelease>>,
    state: Arc<ServerState>,
    metadata: Arc<AttemptMetadata>,
    runtime: Arc<SdkRuntime>,
}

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
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let start = self.runtime.now();
        let fresh = fresh_logging(&self.state, &request.call_type, &request.args)?;
        let lend = Lend::new(
            request.logging.as_ref().map(|held| held.state.as_ref()),
            fresh,
        );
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
        match answer {
            Answer::Json { body, hidden } => {
                let call = JsonCall {
                    handle: request.logging.as_ref(),
                    args: request.args,
                    start,
                };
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

struct JsonCall<'call> {
    handle: Option<&'call LoggingHandle>,
    args: RequestMap,
    start: DateTime<FixedOffset>,
}

impl Executor {
    async fn json(
        &self,
        body: Object,
        hidden: Object,
        mut call: JsonCall<'_>,
    ) -> Result<GenericOutcome, GenericError> {
        let mut fields: RequestMap = converted(body)?;
        fields.insert(HIDDEN_PARAMS.to_owned(), converted(hidden)?);
        let mut answer = Json::Object(fields);
        call.args.shift_remove("api_key");
        let update = MetadataUpdate {
            logging: call.handle,
            call_type: self.name,
            model: text(&call.args, "model"),
            request: &call.args,
            times: CallTimes {
                start: call.start,
                end: self.runtime.now(),
            },
            answer: None,
        };
        update_answer(self.metadata.as_ref(), &mut answer, update).await;
        Ok(GenericOutcome::Json(answer))
    }
}
