use std::sync::Arc;

use betterlite_bedrock::aws_endpoints::sts::{StsClientKwargs, StsSettings, sts_client_kwargs};
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_config::sections::Sections;
use betterlite_config::tls::Verification;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_logging::logging_pre_post::env::{DebugSettings, GlobalFlags};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_service_events::wiring::LoggingWiring;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamLoggingJob;
use betterlite_logging::worker::LoggingWorker;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use chrono::Utc;
use uuid::Uuid;

use super::error::PassThroughStateError;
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

// the openai pass-through logger's pre and post call read no per-request privacy decision, as the proxy-only failure log reads none
const NO_DECISION: Decision = Decision {
    content: false,
    key_info: false,
};

// What the inputs take from the cost slot, the tokenizer and the environment, each built once per runtime
struct Built {
    service: Arc<CostService<ProviderFormulas>>,
    prices: Arc<SharedPrices>,
    billing: Arc<dyn BillingTokenCounter>,
    collected: CollectedCounter,
    costs: StreamCostPorts,
    worker: Arc<LoggingWorker<StreamLoggingJob>>,
    redactor: Arc<Redactor>,
    aws_sts: Arc<StsClientKwargs>,
    tinyfish: RunSettings,
    globals: GlobalFlags,
}

// B8931's one runtime per process: the first mount stores it in Shared.pass_through_logging and every later mount reads that one
pub fn shared_runtime(
    state: &ServerState,
    wiring: &LoggingWiring,
    credentials: &Arc<SharedEndpointRouter>,
) -> Result<Arc<PassThroughRuntime>, PassThroughStateError> {
    let slot = &state.shared.pass_through_logging;
    if let Some(runtime) = slot.get() {
        return Ok(Arc::clone(runtime));
    }
    let built = built(state, wiring)?;
    let runtime = Arc::new(PassThroughRuntime::new(inputs(
        state,
        wiring,
        credentials,
        built,
    )));
    Ok(Arc::clone(slot.get_or_init(|| runtime)))
}

// The billing counter is the proxy's own token_counter, and the stream costs price over the same cost service
fn built(state: &ServerState, wiring: &LoggingWiring) -> Result<Built, PassThroughStateError> {
    let Ok(service) = &state.cost_service.service else {
        return Err(PassThroughStateError::CostService);
    };
    let (billing, costs) = billing_costs(state)?;
    let worker = LoggingWorker::start(wiring.worker_settings)
        .map_err(|source| PassThroughStateError::Worker { source })?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .map_err(|source| PassThroughStateError::Redactor { source })?;
    let privacy = state.config.sections.logging_privacy;
    Ok(Built {
        service: Arc::clone(service),
        prices: Arc::new(SharedPrices {
            inner: Arc::<CostService<ProviderFormulas>>::clone(service),
        }),
        billing,
        collected: CollectedCounter::bundled().ok_or(PassThroughStateError::Vocabulary)?,
        costs,
        worker: Arc::new(worker),
        redactor: Arc::new(redactor),
        aws_sts: Arc::new(sts_kwargs(state)?),
        tinyfish: tinyfish_settings(state),
        globals: GlobalFlags {
            log_raw_request_response: false,
            turn_off_message_logging: privacy.turn_off_message_logging,
        },
    })
}

// _response_cost_calculator's token_counter over the bundled catalog, and the stream cost ports over it
fn billing_costs(
    state: &ServerState,
) -> Result<(Arc<dyn BillingTokenCounter>, StreamCostPorts), PassThroughStateError> {
    let shared = &state.shared;
    let client = Arc::new(shared.http.clone());
    let counter = runtime_counter(&state.config, &client, &shared.bundled_catalog)
        .map_err(|source| PassThroughStateError::Counter { source })?;
    let billing: Arc<dyn BillingTokenCounter> = Arc::new(TokenizerCounter {
        counter: Arc::new(counter),
    });
    let ptu_cost_attribution = load_ptu_cost_flag(&shared.secrets, &shared.environment);
    let costs = server_stream_costs(state, Arc::clone(&billing), ptu_cost_attribution)
        .ok_or(PassThroughStateError::CostService)?;
    Ok((billing, costs))
}

// _build_sts_client_kwargs with no STS endpoint of its own: the pass-through pricing reads the region from the environment
fn sts_kwargs(state: &ServerState) -> Result<StsClientKwargs, PassThroughStateError> {
    let environment = &state.shared.environment;
    let settings = StsSettings {
        endpoint: None,
        aws_region: environment.get("AWS_REGION").map(String::as_str),
        aws_default_region: environment.get("AWS_DEFAULT_REGION").map(String::as_str),
        configured_region: None,
    };
    sts_client_kwargs(&settings, Verification::Enabled)
        .map_err(|source| PassThroughStateError::Sts { source })
}

// TinyFish's Agent base and step rate from the environment Shared copied at startup, never the process
fn tinyfish_settings(state: &ServerState) -> RunSettings {
    let environment = &state.shared.environment;
    RunSettings {
        api_base: api_base_from_text(environment.get(API_BASE_VARIABLE).map(String::as_str)),
        cost_per_step: cost_per_step_from_text(environment.get(COST_VARIABLE).map(String::as_str)),
    }
}

// The catalog stays the bundled one until B10427 hands the runtime the live cost map
fn inputs(
    state: &ServerState,
    wiring: &LoggingWiring,
    credentials: &Arc<SharedEndpointRouter>,
    built: Built,
) -> RuntimeInputs {
    let shared = &state.shared;
    let sections = &state.config.sections;
    RuntimeInputs {
        cost_service: built.service,
        billing_counter: built.billing,
        relay_counter: Arc::new(built.collected.clone()),
        prices: built.prices,
        catalog: Arc::clone(&shared.bundled_catalog),
        payload_builder: Arc::clone(&wiring.success.payload_builder),
        success: Arc::clone(&wiring.success),
        stream_assembler: Arc::clone(&shared.stream_assembler),
        worker: built.worker,
        tasks: shared.http.tracker.clone(),
        http: shared.http.clone(),
        clock: Arc::clone(&wiring.success.clock),
        credentials: Arc::clone(credentials),
        router_views: Arc::clone(&shared.router_views),
        aws: Arc::new(shared.aws_credentials.clone()),
        aws_sts: built.aws_sts,
        tinyfish: built.tinyfish,
        fal_queue_base: Sections::fal_queue_settings(&shared.environment).1,
        cost_injection_enabled: sections.stream_usage_cost.enabled,
        request_headers: sections.request_headers.clone(),
        validate_end_user_id_in_db: sections.end_user_registry.validate_end_user_id_in_db,
        redactor: built.redactor,
        debug: DebugSettings::default(),
        globals: built.globals,
        decision: NO_DECISION,
        identify: Uuid::new_v4,
        unix_now: || Utc::now().timestamp(),
        embedding_engine: built.collected.engine.clone(),
        gemini_counter: Some(built.collected.clone()),
        usage_counter: Arc::new(built.collected),
        stream_recorder: built.costs.recorder,
        stream_calculator: built.costs.calculator,
    }
}
