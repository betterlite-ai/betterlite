#![allow(
    clippy::disallowed_types,
    reason = "the pass-through logging, MCP area, router completion, chat calls, router calls, strategy registration and SSO slots start empty and their owners fill each once"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use betterlite_bedrock::credentials::chain::{AwsCredentialChain, ChainError};
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
#[cfg(any(test, feature = "testing"))]
use betterlite_config::loader::startup::process_environment;
#[cfg(any(test, feature = "testing"))]
use betterlite_config::types::Config;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::stream_log_assembly::LoggedStreamAssembler;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::ports::StreamAssembler;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::execution::ChatExecutor;
#[cfg(any(test, feature = "testing"))]
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::hooks::semantic_filter_proxy::SemanticFilterSlot;
use betterlite_vertex::gemini_response::logging::transform;
use thiserror::Error;
use tokio_util::task::TaskTracker;

#[cfg(any(test, feature = "testing"))]
use crate::admission_control::in_flight::InFlightRequests;
use crate::budget_services::BudgetServices;
use crate::budget_services::error::BudgetServicesError;
use crate::budget_services::production::{ProductionBudget, build};
#[cfg(any(test, feature = "testing"))]
use crate::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};
use crate::proxy_logging::state::callbacks::add_proxy_callbacks;
use crate::router_views::RouterViews;
use crate::routing::routing_value_store::wall_clock;
use crate::server::inputs::StartupOutputs;
#[cfg(any(test, feature = "testing"))]
use crate::server::inputs::memory::InMemoryError;
use crate::shared_ports::agents::SharedAgents;
use crate::state::shared::{ChatCallsSlot, Shared};

// LiteLLM's InMemoryCache max_size_per_item, in KiB
pub(crate) const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

#[derive(Debug, Error)]
pub enum SharedStateError {
    #[error("the AWS credential chain cannot be built")]
    AwsCredentials(#[source] Box<ChainError>),
    #[error("the budget services cannot be built")]
    Budget(#[source] Box<BudgetServicesError>),
    #[error("the shared memory and Redis cache cannot be built")]
    Cache(#[source] Box<BackendError>),
    #[cfg(any(test, feature = "testing"))]
    #[error("the in-memory startup values cannot be built")]
    InMemory(#[source] Box<InMemoryError>),
}

struct SharedValues {
    model_cost: Arc<CatalogStore>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
    stream_assembler: Arc<dyn StreamAssembler>,
    startup: StartupOutputs,
    tasks: TaskTracker,
    reservations_enabled: bool,
}

// what Shared builds once over the lifespan's values
struct Derived {
    aws_credentials: AwsCredentialChain,
    cache: Arc<DualCache<LocalMemoryOps>>,
    tool_calls: Arc<ToolCallStore>,
    router_views: Arc<RouterViews>,
    agents: Arc<SharedAgents>,
    budget: Arc<BudgetServices>,
}

// the one AWS credential chain the process shares reads the lifespan's secret lookup
fn derive(values: &SharedValues) -> Result<Derived, SharedStateError> {
    let startup = &values.startup;
    let environment = values.environment.clone();
    let secrets = Arc::clone(&startup.live_secrets.lookup);
    let aws_credentials =
        AwsCredentialChain::from_environment(environment, &values.client, secrets)
            .map_err(|source| SharedStateError::AwsCredentials(Box::new(source)))?;
    let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock())
        .map_err(|source| SharedStateError::Cache(Box::new(source)))?;
    let settings = DualCacheSettings::from_environment(&values.environment);
    let cache = DualCache::new(Arc::new(memory), startup.redis.usage.clone(), settings);
    let budget = build(ProductionBudget {
        db: startup.db.clone(),
        auth_cache: Arc::clone(&startup.auth_cache),
        catalog: Arc::clone(&values.model_cost.load().catalog),
        tasks: values.tasks.clone(),
        reservations_enabled: values.reservations_enabled,
        spend_counter_cache: Arc::clone(&startup.spend_counter_cache),
    })
    .map_err(|source| SharedStateError::Budget(Box::new(source)))?;
    let store = startup.db.as_deref().cloned();
    let agents = SharedAgents::new(
        Arc::clone(&startup.agents),
        store,
        Arc::clone(&startup.proxy_config),
    );
    let handle = Arc::clone(&startup.router);
    Ok(Derived {
        aws_credentials,
        cache: Arc::new(cache),
        tool_calls: Arc::clone(&startup.tool_calls),
        router_views: Arc::new(RouterViews { handle }),
        agents: Arc::new(agents),
        budget: budget.services,
    })
}

#[expect(clippy::too_many_lines, reason = "one line per Shared field")]
fn assemble(values: SharedValues, derived: Derived) -> Shared {
    // the lifespan port's slot when the runner installed one, else an empty one nothing fills
    let logging = &values.startup.proxy_logging;
    let semantic_filter = logging
        .core
        .semantic_filter
        .get()
        .map(Arc::clone)
        .unwrap_or_default();
    add_proxy_callbacks(logging, Arc::<SemanticFilterSlot>::clone(&semantic_filter));
    Shared {
        model_cost: values.model_cost,
        http: values.client.clone(),
        client: values.client,
        aws_credentials: derived.aws_credentials,
        environment: values.environment,
        python_hooks: values.startup.python_hooks,
        legacy_providers: values.startup.legacy_providers,
        stream_assembler: values.stream_assembler,
        prometheus_registry: values.startup.prometheus_registry,
        in_flight: values.startup.in_flight,
        shutdown: values.startup.shutdown,
        db: values.startup.db,
        routed_db: values.startup.routed_db,
        redis: values.startup.redis,
        model_sync: values.startup.model_sync,
        config_sync: values.startup.config_sync,
        cli: values.startup.cli,
        auth_cache: values.startup.auth_cache,
        cache: derived.cache,
        tool_calls: derived.tool_calls,
        response_cache: values.startup.response_cache,
        cache_reinit: values.startup.cache_reinit,
        cache_settings: values.startup.cache_settings,
        cache_writes: values.startup.cache_writes,
        secrets: Arc::clone(&values.startup.live_secrets.lookup),
        live_secrets: values.startup.live_secrets,
        plugins: values.startup.plugins,
        jwt_signer: values.startup.jwt_signer,
        proxy_logging: values.startup.proxy_logging,
        callbacks: values.startup.callbacks,
        semantic_filter,
        guardrails: values.startup.guardrails,
        policy_registry: Arc::clone(&values.startup.policies.policies),
        attachment_registry: Arc::clone(&values.startup.policies.attachments),
        policies: values.startup.policies,
        router: values.startup.router,
        router_views: derived.router_views,
        credentials: values.startup.credentials,
        periodic_reloads: values.startup.periodic_reloads,
        model_reconcile_lock: values.startup.model_reconcile_lock,
        gateway_requests: values.startup.gateway_requests,
        vantage_loggers: values.startup.vantage_loggers,
        spend_producer: values.startup.spend_producer,
        spend_runtime: values.startup.spend_runtime,
        failure_alerts: values.startup.failure_alerts,
        spend_counter_cache: values.startup.spend_counter_cache,
        proxy_config: values.startup.proxy_config,
        prompts: values.startup.prompts,
        agents: derived.agents,
        mcp_registry: values.startup.mcp_registry,
        vector_stores: values.startup.vector_stores,
        budget: derived.budget,
        // no lifespan step starts a trace receiver yet, so the trace routes answer 501
        trace_receiver: None,
        pass_through_logging: OnceLock::new(),
        mcp_area: OnceLock::new(),
        router_completion: OnceLock::new(),
        chat_calls: ChatCallsSlot::default(),
        router_calls: OnceLock::new(),
        strategies: Arc::new(OnceLock::new()),
        spend_logs_row_count: values.startup.spend_logs_row_count,
        sso: OnceLock::new(),
    }
}

pub(crate) async fn shared_from_startup(
    executor: &ChatExecutor,
    startup: StartupOutputs,
    tasks: &TaskTracker,
    reservations_enabled: bool,
) -> Result<Arc<Shared>, SharedStateError> {
    let environment = startup.live_secrets.environment.lock().await.clone();
    let values = SharedValues {
        model_cost: Arc::clone(&executor.model_cost),
        client: executor.client.clone(),
        environment,
        stream_assembler: Arc::new(LoggedStreamAssembler {
            chat: ChatStreamAssembler,
            gemini: transform,
        }),
        startup,
        tasks: tasks.clone(),
        reservations_enabled,
    };
    let derived = derive(&values)?;
    Ok(Arc::new(assemble(values, derived)))
}

#[cfg(any(test, feature = "testing"))]
pub(crate) fn shared(
    model_cost: Arc<CatalogStore>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
) -> Result<Shared, SharedStateError> {
    let startup = StartupOutputs::in_memory(&model_cost)
        .map_err(|source| SharedStateError::InMemory(Box::new(source)))?;
    let values = SharedValues {
        model_cost,
        client,
        environment,
        stream_assembler: Arc::new(ChatStreamAssembler),
        startup,
        tasks: TaskTracker::new(),
        // the in-memory values have no database to settle a reservation
        reservations_enabled: false,
    };
    let derived = derive(&values)?;
    Ok(assemble(values, derived))
}

// the process environment and the config's drain timeout, over in-memory lifespan values
#[cfg(any(test, feature = "testing"))]
pub fn shared_from_process(
    config: &Config,
    executor: &ChatExecutor,
    python_hooks: Arc<PythonHooks>,
) -> Result<Arc<Shared>, SharedStateError> {
    let mut startup = StartupOutputs::in_memory(&executor.model_cost)
        .map_err(|source| SharedStateError::InMemory(Box::new(source)))?;
    startup.python_hooks = python_hooks;
    let counter: Arc<dyn InFlightCounter> = Arc::<InFlightRequests>::clone(&startup.in_flight);
    let drain = config.sections.health_readiness.graceful_shutdown_timeout;
    startup.shutdown = Arc::new(ShutdownState::new(counter, drain));
    let values = SharedValues {
        model_cost: Arc::clone(&executor.model_cost),
        client: executor.client.clone(),
        environment: process_environment(),
        stream_assembler: Arc::new(LoggedStreamAssembler {
            chat: ChatStreamAssembler,
            gemini: transform,
        }),
        startup,
        tasks: TaskTracker::new(),
        reservations_enabled: false,
    };
    let derived = derive(&values)?;
    Ok(Arc::new(assemble(values, derived)))
}
