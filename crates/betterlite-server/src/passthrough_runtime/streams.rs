use crate::pass_through_logging::anthropic_batch::{ResponseIds, RouterModelIds};
use crate::pass_through_logging::interrupted_stream_usage::InterruptedStreamServices;
// ast-grep-ignore: no-long-names - B3632's free function name
use crate::pass_through_logging::interrupted_stream_usage::record_partial_usage_for_failure;
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::pass_through_logging::stream_fields::Chunk;
use crate::pass_through_logging::tinyfish::billing::{CollectedChunks, SseRun, TinyfishRunBilling};
use crate::pass_through_logging::tinyfish::sse::{run_id_from_sse_frames, sse_poller_spawned};
use crate::router_views::RouterViews;
use crate::stream_usage_cost::{StreamCostCalculator, StreamCostInjector, StreamCostRecorder};
use async_trait::async_trait;
use betterlite_core::api::messages_native_stream::{
    is_message_stop_chunk, is_provider_error_chunk,
};
use betterlite_core::cost::recording::PortFailure;
use betterlite_logging::passthrough_stream_lifecycle::cost_injection::StreamCostInjection;
use betterlite_logging::passthrough_stream_lifecycle::partial_usage::AnthropicPartialUsage;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_logging::passthrough_stream_logging::router::AnthropicFrameProbe;
use betterlite_logging::passthrough_stream_logging::tinyfish::{
    TinyfishCollectedChunks, TinyfishStreamBilling,
};
use betterlite_logging::passthrough_stream_logging::types::{HandlerError, HandlerOutcome};
use betterlite_models::decisions::Json;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::Message;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::ptr::from_ref;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use uuid::Uuid;

// B3632's services take sized collaborators, so the shared trait objects are lent through these views.
struct LentCost<'cost>(&'cost dyn ResponseCostService);
impl ResponseCostService for LentCost<'_> {
    fn completion_cost(&self, request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        self.0.completion_cost(request)
    }
}
struct LentCounter<'counter>(&'counter dyn UsageTokenCounter);
#[async_trait]
impl UsageTokenCounter for LentCounter<'_> {
    async fn count_response_text(&self, model: &str, text: &str) -> Result<i64, CountError> {
        self.0.count_response_text(model, text).await
    }
    async fn count_text(&self, text: &str) -> Result<i64, CountError> {
        self.0.count_text(text).await
    }
    async fn count_messages(
        &self,
        model: &str,
        messages: Option<&[Message]>,
    ) -> Result<i64, CountError> {
        self.0.count_messages(model, messages).await
    }
}

// B8611's current router view answers the batch loggers' model ids, with team models included as LiteLLM does.
pub struct RouterViewModelIds {
    pub views: Arc<RouterViews>,
}
impl RouterModelIds for RouterViewModelIds {
    fn model_ids(&self, model_name: &str) -> Vec<String> {
        let Some(view) = self.views.current() else {
            return Vec::new();
        };
        let snapshot = view.router.catalog_snapshot();
        let indexes = view.router.indexes_snapshot();
        view.router
            .catalog_queries(&snapshot, &indexes)
            .lookup
            .get_model_ids(Some(model_name), false)
            .into_iter()
            .filter_map(|value| match value {
                Json::Text(model_id) => Some(model_id),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect()
    }
}

// B198's id source, the same one the logging objects draw call ids from.
pub struct RuntimeResponseIds {
    pub identify: fn() -> Uuid,
}
impl ResponseIds for RuntimeResponseIds {
    fn new_response_id(&self) -> String {
        (self.identify)().to_string()
    }
}

// B979's message-stop and provider-error probes, with no substring guess in front of them.
pub struct MessageProbe;
impl AnthropicFrameProbe for MessageProbe {
    fn is_message_stop(&self, frames: &[u8]) -> bool {
        is_message_stop_chunk(frames)
    }
    fn is_provider_error(&self, frames: &[u8]) -> bool {
        is_provider_error_chunk(frames)
    }
}

// B3632's reconstruction: the stream's partial usage priced and written into the request's own log.
pub struct InterruptedUsage {
    pub costs: Arc<dyn ResponseCostService>,
    pub counter: Arc<dyn UsageTokenCounter>,
}
impl AnthropicPartialUsage for InterruptedUsage {
    fn record_partial_usage(
        &self,
        logging_obj: &StreamLoggingObject,
        request_body: &Json,
        all_chunks: &[Vec<u8>],
    ) {
        let Json::Object(body) = request_body else {
            tracing::warn!("Anthropic stream failure: the request body is not an object");
            return;
        };
        let chunks: Vec<Chunk> = all_chunks.iter().cloned().map(Chunk::Bytes).collect();
        let mut taken = logging_obj
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(state) = taken.as_mut() else {
            tracing::warn!(
                "Anthropic stream failure: the call log is held by the success dispatch"
            );
            return;
        };
        let costs = LentCost(self.costs.as_ref());
        let counter = LentCounter(self.counter.as_ref());
        let services = InterruptedStreamServices {
            costs: &costs,
            counter: &counter,
        };
        let recorded =
            // ast-grep-ignore: no-long-names - B3632's free function name
            record_partial_usage_for_failure(&mut state.logging, body, &chunks, &services);
        // significant_drop_tightening cannot see that state borrows the guard through the recording call
        drop(taken);
        if let Err(error) = recorded {
            tracing::warn!(%error, "Anthropic stream failure: the partial usage was not recorded");
        }
    }
}

// B8930's byte injector: the enabled flag and the two cost collaborators ride with the runtime.
pub struct StreamCosts {
    pub enabled: bool,
    pub recorder: Arc<dyn StreamCostRecorder>,
    pub calculator: Arc<dyn StreamCostCalculator>,
}
impl StreamCostInjection for StreamCosts {
    fn inject(
        &self,
        frames: &[u8],
        model_name: &str,
        logging_obj: &StreamLoggingObject,
    ) -> Vec<u8> {
        let injector = StreamCostInjector {
            enabled: self.enabled,
            recorder: self.recorder.as_ref(),
            calculator: self.calculator.as_ref(),
        };
        let mut injected = None;
        logging_obj.edit(&mut |state| {
            injected = Some(
                injector
                    .process_bytes(frames, model_name, Some(state))
                    .into_owned(),
            );
        });
        injected.unwrap_or_else(|| frames.to_vec())
    }
}

// The Arc for a borrowed logging object, so the SSE poller can outlive the router call that started it.
#[derive(Default)]
pub struct LoggingObjects {
    objects: Mutex<HashMap<usize, Weak<StreamLoggingObject>>>,
}
impl LoggingObjects {
    // B3609 registers each request's object before the stream router can reach its poller path.
    pub fn register(&self, object: &Arc<StreamLoggingObject>) {
        self.objects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(from_ref(Arc::as_ref(object)).addr(), Arc::downgrade(object));
    }
    fn upgrade(&self, object: &StreamLoggingObject) -> Option<Arc<StreamLoggingObject>> {
        self.objects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&from_ref(object).addr())?
            .upgrade()
    }
}

// B3648's leaf, with B3649's billing service and the run-id scan both seeing one poller marker.
pub struct TinyfishStreams {
    pub billing: Arc<TinyfishRunBilling>,
    pub objects: Arc<LoggingObjects>,
}
#[async_trait]
impl TinyfishStreamBilling for TinyfishStreams {
    fn sse_poller_spawned(&self, logging_obj: &StreamLoggingObject) -> bool {
        sse_poller_spawned(logging_obj)
    }
    fn run_id_from_sse_frames(&self, frames: &[u8]) -> Option<String> {
        run_id_from_sse_frames(frames)
    }
    fn start_sse_run_billing(
        &self,
        run_id: &str,
        logging_obj: &StreamLoggingObject,
        start_time: DateTime<FixedOffset>,
    ) {
        let Some(object) = self.objects.upgrade(logging_obj) else {
            tracing::warn!(
                "TinyFish passthrough: the SSE stream's logging object was not registered; the run is unbilled"
            );
            return;
        };
        let log = Arc::clone(&object.dispatch);
        drop(self.billing.start_sse_run_billing(SseRun {
            run_id: run_id.to_owned(),
            logging_obj: object,
            log,
            start_time,
        }));
    }
    // ast-grep-ignore: no-long-names - B3608's trait method name
    async fn handle_logging_tinyfish_collected_chunks(
        &self,
        call: &TinyfishCollectedChunks<'_>,
    ) -> Result<HandlerOutcome, HandlerError> {
        Ok(self
            .billing
            .handle_logging_tinyfish_collected_chunks(CollectedChunks {
                logging_obj: call.logging_obj,
                lines: call.lines,
            })
            .await)
    }
}
