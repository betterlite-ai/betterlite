pub mod assembly;
pub mod cost;
pub mod graph;
mod live;
pub mod media;
pub mod rates;
pub mod streams;
pub(crate) mod tests;
use self::assembly::AssemblyCallRegistry;
use self::cost::B068Costs;
use self::rates::{CatalogSpeechRates, SharedPrices};
use self::streams::LoggingObjects;
use crate::cost_service::CostService;
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::pass_through_logging::provider_dispatch::dispatcher::ProviderLogDispatcher;
use crate::pass_through_logging::success_completion::completion::PassThroughSuccessCompletion;
use crate::pass_through_logging::tinyfish::billing::RunSettings;
use crate::pass_through_logging::transcribe_logging::TranscribeLogger;
use crate::router_views::RouterViews;
use crate::stream_usage_cost::{StreamCostCalculator, StreamCostRecorder};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_state::RequestReservationBinder;
use betterlite_bedrock::aws_endpoints::sts::StsClientKwargs;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::sections::request_headers::Settings;
use betterlite_core::api::messages_stream_logging::seams::LoggingJob;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::openai_streaming_assembly::RelayTokenCounter;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::env::{DebugSettings, GlobalFlags};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::{
    StandardPayloadBuilder, StreamAssembler, SuccessClock,
};
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
use betterlite_logging::passthrough_stream_lifecycle::cost_injection::StreamCostInjection;
use betterlite_logging::passthrough_stream_lifecycle::partial_usage::AnthropicPartialUsage;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    StreamLoggingJob, StreamLoggingQueue,
};
use betterlite_logging::passthrough_stream_logging::router::StreamLoggingRouter;
use betterlite_logging::passthrough_stream_logging::types::ProviderChunkHandlers;
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_logging::worker::LoggingWorker;
use betterlite_models::source::CatalogStore;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_redact::secret::Redactor;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_tokenizer::engine::Engine;
use std::sync::Arc;
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

// Everything the runtime builds with, taken from the shared server state and never read from the process.
pub struct RuntimeInputs {
    pub cost_service: Arc<CostService<ProviderFormulas>>,
    pub billing_counter: Arc<dyn BillingTokenCounter>,
    pub relay_counter: Arc<dyn RelayTokenCounter>,
    pub prices: Arc<SharedPrices>,
    // Shared.model_cost: every logger the runtime builds loads the live map per call
    pub model_cost: Arc<CatalogStore>,
    pub payload_builder: Arc<dyn StandardPayloadBuilder>,
    pub success: Arc<OwnedSuccessHandler>,
    pub stream_assembler: Arc<dyn StreamAssembler>,
    pub worker: Arc<LoggingWorker<StreamLoggingJob>>,
    // /v1/messages streams log through their own job type, started with the same settings as worker
    pub messages_worker: Arc<LoggingWorker<LoggingJob>>,
    pub tasks: TaskTracker,
    pub http: ProxiedClient,
    pub clock: Arc<dyn SuccessClock>,
    pub credentials: Arc<SharedEndpointRouter>,
    pub router_views: Arc<RouterViews>,
    pub aws: Arc<AwsCredentialChain>,
    pub aws_sts: Arc<StsClientKwargs>,
    pub tinyfish: RunSettings,
    pub fal_queue_base: Option<String>,
    pub cost_injection_enabled: bool,
    pub request_headers: Settings,
    pub validate_end_user_id_in_db: bool,
    pub redactor: Arc<Redactor>,
    pub debug: DebugSettings,
    pub globals: GlobalFlags,
    pub decision: Decision,
    pub identify: fn() -> Uuid,
    pub unix_now: fn() -> i64,
    pub embedding_engine: Engine,
    pub gemini_counter: Option<CollectedCounter>,
    pub usage_counter: Arc<dyn UsageTokenCounter>,
    pub stream_recorder: Arc<dyn StreamCostRecorder>,
    pub stream_calculator: Arc<dyn StreamCostCalculator>,
}

// B3609's stream collaborators, all built once from the same runtime resources.
pub struct StreamHandles {
    pub router: Arc<StreamLoggingRouter>,
    pub cost_injection: Arc<dyn StreamCostInjection>,
    pub partial_usage: Arc<dyn AnthropicPartialUsage>,
    pub queue: Arc<dyn StreamLoggingQueue>,
    pub assembler: Arc<dyn StreamAssembler>,
}

// The assembled pass-through logging runtime: one per server, shared by every route family.
pub struct PassThroughRuntime {
    pub completion: Arc<PassThroughSuccessCompletion>,
    pub passthrough: Arc<PassThroughEndpointLogging>,
    pub dispatcher: Arc<ProviderLogDispatcher>,
    pub chunk_handlers: Arc<ProviderChunkHandlers>,
    pub streaming: StreamHandles,
    pub speech_rates: Arc<CatalogSpeechRates>,
    pub transcribe: Arc<TranscribeLogger>,
    pub logging_objects: Arc<LoggingObjects>,
    pub assembly_calls: Arc<AssemblyCallRegistry>,
    pub tasks: TaskTracker,
    pub success: Arc<OwnedSuccessHandler>,
    pub clock: Arc<dyn SuccessClock>,
    pub worker: Arc<LoggingWorker<StreamLoggingJob>>,
    pub messages_worker: Arc<LoggingWorker<LoggingJob>>,
    // The tracker and server shutdown paths must wait for the same drain, even when it times out.
    pub workers_stopped: OnceCell<()>,
}
impl PassThroughRuntime {
    #[must_use]
    pub fn new(inputs: RuntimeInputs) -> Self {
        let costs = Arc::new(B068Costs {
            service: Arc::clone(&inputs.cost_service),
            counter: Arc::clone(&inputs.billing_counter),
        });
        let prices = Arc::clone(&inputs.prices);
        let rates = Arc::new(CatalogSpeechRates { prices });
        graph::assemble(inputs, &costs, rates)
    }
    // One request's reservation binding, as B10088 hands it to the logging state.
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8931 exposes one binder per request
    pub fn binder(&self, reservation: Option<ReservationHandle>) -> Arc<dyn ReservationBinder> {
        Arc::new(RequestReservationBinder { reservation })
    }
    pub async fn stop_workers(&self) {
        let drain = async {
            let initial_messages = self.messages_worker.stats();
            let initial_streams = self.worker.stats();
            let pending = initial_messages
                .pending
                .saturating_add(initial_streams.pending);
            if pending == 0 {
                tracing::debug!("[LoggingWorker] atexit: Queue is empty");
            } else {
                tracing::info!("[LoggingWorker] atexit: Flushing {pending} remaining events...");
            }
            let messages = self.messages_worker.stop().await;
            let streams = self.worker.stop().await;
            if !messages.drained || !streams.drained {
                tracing::warn!(
                    messages = messages.dropped.saturating_add(messages.cancelled),
                    streams = streams.dropped.saturating_add(streams.cancelled),
                    "the pass-through stream logging workers stopped before their queues drained"
                );
            }
            if pending != 0 {
                let completed = messages
                    .completed
                    .saturating_sub(initial_messages.completed)
                    .saturating_add(streams.completed.saturating_sub(initial_streams.completed));
                tracing::info!("[LoggingWorker] atexit: Successfully flushed {completed} events!");
            }
        };
        self.workers_stopped.get_or_init(|| drain).await;
    }
}
