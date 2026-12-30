use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, Weak};
use std::time::Duration;

use betterlite_bedrock::aws_endpoints::error::AwsEndpointError;
use betterlite_bedrock::aws_endpoints::sts::{StsClientKwargs, StsSettings, sts_client_kwargs};
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_config::sections::Sections;
use betterlite_config::tls::Verification;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_logging::logging_pre_post::env::{DebugSettings, GlobalFlags};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_service_events::wiring::LoggingWiring;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamLoggingJob;
use betterlite_logging::worker::{LoggingWorker, WorkerSettings};
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_tokenizer::count::Counter;
use chrono::Utc;
use tokio::runtime::Handle;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::DepsError;
use crate::app::inference::router_calls::slot::chat_calls;
use crate::cost_service::CostService;
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::pass_through_logging::tinyfish::billing::RunSettings;
use crate::pass_through_logging::tinyfish::settings::{
    API_BASE_VARIABLE, COST_VARIABLE, api_base_from_text, cost_per_step_from_text,
};
use crate::passthrough_runtime::cost::recorder::{StreamCostPorts, server_stream_costs};
use crate::passthrough_runtime::rates::SharedPrices;
use crate::passthrough_runtime::{PassThroughRuntime, RuntimeInputs};
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;
use crate::state::shared::Shared;

// The cost service's catalog lookup, which loads Shared.model_cost per call, so a cost map reload reaches every rate.
pub struct ServicePrices(pub Arc<CostService<ProviderFormulas>>);

impl PriceLookup for ServicePrices {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        PriceLookup::effective_model_info(&self.0.lookup, model, custom_llm_provider)
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        self.0.lookup.raw_cost_map_entry(key)
    }

    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        PriceLookup::effective_priced_model(&self.0.lookup, model, custom_llm_provider)
    }
}

// The chat calls' tokenizer for billing and usage, the bundled one for relays, and the stream cost ports over the one service.
struct Counters {
    billing: Arc<dyn BillingTokenCounter>,
    usage: Arc<dyn UsageTokenCounter>,
    collected: CollectedCounter,
    costs: StreamCostPorts,
}

// how often the drain waiter looks for the outbound tracker's close
const CLOSE_POLL: Duration = Duration::from_millis(100);

// litellm/constants.py L641: LiteLLM's exit flush of the queued logging jobs stops after this many seconds
const CLEAR_QUEUE_VARIABLE: &str = "MAX_TIME_TO_CLEAR_QUEUE";
const DEFAULT_CLEAR_QUEUE: Duration = Duration::from_secs(5);

// Everything the runtime inputs take that can fail, built before the inputs are filled.
struct Built {
    service: Arc<CostService<ProviderFormulas>>,
    wiring: Arc<LoggingWiring>,
    counters: Counters,
    worker: Arc<LoggingWorker<StreamLoggingJob>>,
    credentials: SharedEndpointRouter,
    sts: StsClientKwargs,
    tinyfish: RunSettings,
    redactor: Redactor,
    globals: GlobalFlags,
    decision: Decision,
}

// B8931's one runtime: the first mount stores it in Shared and every later build reads the stored Arc.
pub fn shared_runtime(state: &Arc<ServerState>) -> Result<Arc<PassThroughRuntime>, DepsError> {
    let slot = &state.shared.pass_through_logging;
    if let Some(kept) = slot.get() {
        return Ok(Arc::clone(kept));
    }
    let parts = built(state)?;
    let worker = Arc::clone(&parts.worker);
    let inputs = runtime_inputs(&state.shared, &state.config.sections, parts);
    let assembled = Arc::new(PassThroughRuntime::new(inputs));
    let stored = slot.get_or_init(|| Arc::clone(&assembled));
    // a build that lost the race stops its worker at once; the stored one drains when the server closes its outbound tracker
    let owner = if Arc::ptr_eq(stored, &assembled) {
        Arc::downgrade(state)
    } else {
        Weak::new()
    };
    stop_worker(&state.shared.http.tracker, worker, owner);
    Ok(Arc::clone(stored))
}

// ShutdownState exposes only a flag, so one tracked waiter stops the worker once the outbound tracker closes or its server is gone
pub fn stop_worker<Owner: Send + Sync + 'static>(
    tracker: &TaskTracker,
    worker: Arc<LoggingWorker<StreamLoggingJob>>,
    owner: Weak<Owner>,
) {
    let Ok(handle) = Handle::try_current() else {
        return;
    };
    let closing = tracker.clone();
    let waiter = async move {
        while owner.strong_count() > 0 && !closing.is_closed() {
            sleep(CLOSE_POLL).await;
        }
        let report = worker.stop().await;
        if !report.drained {
            tracing::warn!(
                pending = report.dropped,
                "the pass-through stream logging worker stopped before its queue drained"
            );
        }
    };
    let _task = tracker.spawn_on(waiter, &handle);
}

// the stream worker drains as long as LiteLLM's exit flush, so the default fits the 5 s outbound wait
pub fn worker_settings(
    base: WorkerSettings,
    environment: &BTreeMap<String, String>,
) -> Result<WorkerSettings, DepsError> {
    let set = environment
        .get(CLEAR_QUEUE_VARIABLE)
        .filter(|value| !value.is_empty());
    let drain = match set {
        None => DEFAULT_CLEAR_QUEUE,
        Some(text) => {
            let seconds = text.trim().parse::<f64>().map_err(DepsError::ClearQueue)?;
            // LiteLLM's float comparison: below zero stops at once, inf or nan never stops
            if seconds.is_sign_negative() {
                Duration::ZERO
            } else {
                Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX)
            }
        }
    };
    let mut settings = base;
    settings.shutdown_drain = drain;
    Ok(settings)
}

fn built(state: &Arc<ServerState>) -> Result<Built, DepsError> {
    let shared = &state.shared;
    let privacy = state.config.sections.logging_privacy;
    let service = state
        .cost_service
        .service
        .as_ref()
        .map_err(|_unbuilt| DepsError::CostService)?;
    let wiring = Slot::wiring(state).map_err(|error| DepsError::Logging(Box::new(error)))?;
    let counted = counters(state)?;
    let sts = sts_kwargs(&shared.environment).map_err(|error| DepsError::Sts(Box::new(error)))?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .map_err(|error| DepsError::Redaction(Box::new(error)))?;
    let settings = worker_settings(wiring.worker_settings, &shared.environment)?;
    // the worker starts its tasks, so it starts only once nothing after it can fail
    let worker = LoggingWorker::start(settings)
        .map(Arc::new)
        .map_err(|error| DepsError::Worker(Box::new(error)))?;
    Ok(Built {
        service: Arc::clone(service),
        wiring,
        counters: counted,
        worker,
        credentials: credentials(shared),
        sts,
        tinyfish: tinyfish(&shared.environment),
        redactor,
        globals: GlobalFlags {
            log_raw_request_response: false,
            turn_off_message_logging: privacy.turn_off_message_logging,
        },
        decision: Decision {
            content: privacy.turn_off_message_logging,
            key_info: privacy.redact_user_api_key_info,
        },
    })
}

fn counters(state: &ServerState) -> Result<Counters, DepsError> {
    let chat = chat_calls(state).map_err(|error| DepsError::ChatCalls(Box::new(error)))?;
    let usage: Arc<dyn UsageTokenCounter> = Arc::<Counter>::clone(&chat.counter);
    let billing: Arc<dyn BillingTokenCounter> = Arc::new(TokenizerCounter {
        counter: Arc::clone(&chat.counter),
    });
    let ptu = load_ptu_cost_flag(&state.shared.secrets, &state.shared.environment);
    let costs =
        server_stream_costs(state, Arc::clone(&billing), ptu).ok_or(DepsError::CostService)?;
    let collected = CollectedCounter::bundled().ok_or(DepsError::Tokenizer)?;
    Ok(Counters {
        billing,
        usage,
        collected,
        costs,
    })
}

// the one router Shared holds, with the router's own live secrets read once outside its lock
fn credentials(shared: &Shared) -> SharedEndpointRouter {
    let router = Arc::clone(&shared.config_sync.pass_through.credentials);
    let secrets = router
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .secrets
        .clone();
    SharedEndpointRouter { router, secrets }
}

// boto3's STS client for the Transcribe price reads: no endpoint override and the process region
fn sts_kwargs(environment: &BTreeMap<String, String>) -> Result<StsClientKwargs, AwsEndpointError> {
    let settings = StsSettings {
        endpoint: None,
        aws_region: environment.get("AWS_REGION").map(String::as_str),
        aws_default_region: environment.get("AWS_DEFAULT_REGION").map(String::as_str),
        configured_region: None,
    };
    sts_client_kwargs(&settings, Verification::Enabled)
}

fn tinyfish(environment: &BTreeMap<String, String>) -> RunSettings {
    RunSettings {
        api_base: api_base_from_text(environment.get(API_BASE_VARIABLE).map(String::as_str)),
        cost_per_step: cost_per_step_from_text(environment.get(COST_VARIABLE).map(String::as_str)),
    }
}

fn runtime_inputs(shared: &Shared, sections: &Sections, built: Built) -> RuntimeInputs {
    RuntimeInputs {
        cost_service: Arc::clone(&built.service),
        billing_counter: built.counters.billing,
        relay_counter: Arc::new(built.counters.collected.clone()),
        prices: Arc::new(SharedPrices {
            inner: Arc::new(ServicePrices(built.service)),
        }),
        model_cost: Arc::clone(&shared.model_cost),
        payload_builder: Arc::clone(&built.wiring.success.payload_builder),
        success: Arc::clone(&built.wiring.success),
        stream_assembler: Arc::clone(&shared.stream_assembler),
        worker: built.worker,
        tasks: shared.http.tracker.clone(),
        http: shared.http.clone(),
        clock: Arc::clone(&built.wiring.success.clock),
        credentials: Arc::new(built.credentials),
        router_views: Arc::clone(&shared.router_views),
        aws: Arc::new(shared.aws_credentials.clone()),
        aws_sts: Arc::new(built.sts),
        tinyfish: built.tinyfish,
        fal_queue_base: Sections::fal_queue_settings(&shared.environment).1,
        cost_injection_enabled: sections.stream_usage_cost.enabled,
        request_headers: sections.request_headers.clone(),
        validate_end_user_id_in_db: sections.end_user_registry.validate_end_user_id_in_db,
        redactor: Arc::new(built.redactor),
        debug: DebugSettings::default(),
        globals: built.globals,
        decision: built.decision,
        identify: Uuid::new_v4,
        unix_now: || Utc::now().timestamp(),
        embedding_engine: built.counters.collected.engine.clone(),
        gemini_counter: Some(built.counters.collected),
        usage_counter: built.counters.usage,
        stream_recorder: built.counters.costs.recorder,
        stream_calculator: built.counters.costs.calculator,
    }
}
