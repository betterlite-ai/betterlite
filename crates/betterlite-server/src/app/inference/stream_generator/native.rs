use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_records::sync::sync_log_target;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::parked_stream::{ParkedArgs, StreamCompletion};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_tokenizer::count::Counter;
use serde::Serialize;

use crate::app::inference::chat_stream::logging::{
    ChatRequestLogging, LoggedRequest, disconnect_cleanup,
};
use crate::app::inference::success_logging::deferred::StreamSuccess;
use crate::app::inference::success_logging::write_back::write_back_edits;
use crate::guardrails::pipeline_executor::data::{RECORDS_KEY, metadata_key};
use crate::guardrails::proxy_stream_wrapper::env::SharedRequestData;
use crate::passthrough_runtime::cost::slot_costs::SlotCosts;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::deferred_stream::arming::{RequestArm, StreamProducer, arm_request};
use crate::spend::estimates::counter::TokenizerCounter;
use crate::sse_data_generator::types::StreamCleanup;
use crate::state::ServerState;

pub(crate) mod tests;

#[derive(Clone)]
pub(crate) struct NativeLog {
    pub(crate) route_type: RouteType,
    pub(crate) success: Arc<StreamSuccess>,
}

pub(crate) struct ArmedStream {
    pub(crate) parking: Arc<RequestParking>,
    pub(crate) cleanup: Arc<dyn StreamCleanup<UserAPIKeyAuth>>,
}

impl NativeLog {
    pub(crate) async fn arm<Data>(
        &self,
        server: &Arc<ServerState>,
        counter: Option<&Arc<Counter>>,
        key: &UserAPIKeyAuth,
        data: &Data,
    ) -> Option<ArmedStream>
    where
        Data: Serialize + Sync,
    {
        // Startup supplies both ports. Standalone generators can run without the server's logging runtime.
        let runtime = server.shared.pass_through_logging.get()?;
        let tokens = counter?;
        let request_data = match convert(data) {
            Ok(fields) => fields,
            Err(error) => {
                tracing::warn!(%error, "the native stream could not defer its success log");
                return None;
            }
        };
        let arm = RequestArm {
            producer: StreamProducer::Native(Arc::clone(&runtime.streaming.queue)),
            route_type: self.route_type,
            key: Arc::new(key.clone()),
            request_data,
            state: Arc::clone(&self.success.state),
            success: Arc::<StreamSuccess>::clone(&self.success),
            costs: Arc::new(SlotCosts {
                server: Arc::clone(server),
                counter: Arc::new(TokenizerCounter {
                    counter: Arc::clone(tokens),
                }),
            }),
            logging: Arc::clone(&server.shared.proxy_logging),
            tasks: server.shared.http.tracker.clone(),
        };
        let parking = arm_request(arm).await?;
        Some(self.bind(server, tokens, parking))
    }

    fn bind(
        &self,
        server: &ServerState,
        tokens: &Arc<Counter>,
        parking: Arc<RequestParking>,
    ) -> ArmedStream {
        let before = Arc::new(metadata(&parking.request_data, false));
        let mut state = parking.state.lock().unwrap_or_else(PoisonError::into_inner);
        let call_id = state.litellm_call_id.clone();
        if let Some(inner) = state.parked.on_complete.take() {
            state.parked.on_complete = Some(Arc::new(WithGuardrailEdits {
                inner,
                before,
                data: parking.request_data.clone(),
                state: Arc::clone(&parking.state),
            }));
        }
        drop(state);
        let logging = ChatRequestLogging {
            logged: Some(LoggedRequest {
                state: Arc::clone(&parking.state),
                parking: Some((Arc::clone(tokens), Some(Arc::clone(&parking)))),
                success: Arc::clone(&self.success.exit.handler),
            }),
            tracker: server.shared.http.tracker.clone(),
            now: SystemTime::now,
        };
        ArmedStream {
            parking,
            cleanup: Arc::new(disconnect_cleanup(server, Arc::new(logging), &call_id)),
        }
    }
}

// The native completion skips chat's second guardrail pass, but its log still shares the iterator's metadata edits.
#[derive(Clone)]
struct WithGuardrailEdits {
    inner: Arc<dyn StreamCompletion>,
    before: Arc<JsonMap>,
    data: SharedRequestData,
    state: Arc<Mutex<LoggingState>>,
}

impl StreamCompletion for WithGuardrailEdits {
    fn complete(&self, args: ParkedArgs) -> StreamWork {
        // The wrapper takes the job before dropping a failing stage. Read its edits when the job runs.
        let edits = self.clone();
        Box::pin(async move {
            let after = metadata(&edits.data, true);
            write_back_edits(&edits.state, &edits.before, &after);
            edits.inner.complete(args).await;
        })
    }
}

fn metadata(data: &SharedRequestData, sync_records: bool) -> JsonMap {
    let current = data.0.lock().unwrap_or_else(PoisonError::into_inner);
    let mut buckets = RequestData::new();
    for key in ["metadata", "litellm_metadata"] {
        if let Some(value) = current.get(key) {
            buckets.insert(key.to_owned(), value.clone());
        }
    }
    // Exclude the records from the baseline so both logging maps get even those written before arming.
    if let Some(GuardrailValue::Object(fields)) = buckets.get_mut("metadata") {
        fields.remove(RECORDS_KEY);
    }
    // An unused stage list must not mask records already present on the logging object.
    if let Some(GuardrailValue::Object(fields)) = buckets.get_mut("litellm_metadata")
        && matches!(fields.get(RECORDS_KEY), Some(GuardrailValue::Array(entries)) if entries.is_empty())
    {
        fields.remove(RECORDS_KEY);
    }
    let mut target = GuardrailLogTarget {
        litellm_params: Some(buckets),
        model_call_params: None,
    };
    if sync_records {
        sync_log_target(&current, &mut target);
    }
    drop(current);
    convert(&target.litellm_params).unwrap_or_else(|error| {
        tracing::warn!(%error, "the native stream's guardrail metadata could not be read");
        JsonMap::new()
    })
}

// Iterator stages merge appends only when every stage copied the same initial list.
pub(super) fn prepare_records(data: &mut RequestData) {
    let key = metadata_key(data);
    let mut fields = if let Some(GuardrailValue::Object(bucket)) = data.remove(key) {
        bucket
    } else {
        RequestData::new()
    };
    let records = match fields.remove(RECORDS_KEY) {
        Some(GuardrailValue::Array(entries)) => entries,
        Some(GuardrailValue::Null) | None => Vec::new(),
        Some(single) => vec![single],
    };
    fields.insert(RECORDS_KEY.to_owned(), GuardrailValue::Array(records));
    data.insert(key.to_owned(), GuardrailValue::Object(fields));
}
