#![allow(
    clippy::disallowed_types,
    reason = "the pass-through logging, MCP area, router completion, chat calls, router calls and SSO slots start empty and their owners fill each once"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use betterlite_bedrock::credentials::chain::{AwsCredentialChain, ChainError};
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
#[cfg(any(test, feature = "testing"))]
use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::audit_events::Settings as AuditEventsSettings;
use betterlite_config::types::Config;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::stream_log_assembly::LoggedStreamAssembler;
use betterlite_env::EnvError;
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
use crate::budget_services::production::{ProductionBudget, build};
use crate::budget_services::{BudgetServices, error::BudgetServicesError};
#[cfg(any(test, feature = "testing"))]
use crate::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};
use crate::proxy_logging::state::callbacks::add_proxy_callbacks;
use crate::router_views::RouterViews;
use crate::routing::routing_value_store::wall_clock;
use crate::routing::strategy_registration::catalog::CatalogError;
use crate::server::inputs::StartupOutputs;
#[cfg(any(test, feature = "testing"))]
use crate::server::inputs::memory::InMemoryError;
use crate::shared_ports::agents::SharedAgents;
use crate::state::shared::general_settings::{SettingsPorts, settings_ports};
use crate::state::shared::{ChatCallsSlot, Shared};
use crate::state::{audit_sink::Parts, central_auth_checks::build::tracker};

#[cfg(any(test, feature = "testing"))]
mod in_memory;
#[cfg(any(test, feature = "testing"))]
pub(crate) use in_memory::shared;
pub(crate) mod tests;

// LiteLLM's InMemoryCache max_size_per_item, in KiB
pub(crate) const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

#[derive(Debug, Error)]
pub enum SharedStateError {
    #[error("strategy registration failed: {0}")]
    StrategyConfig(#[source] Box<CatalogError>),
    #[error("the AWS credential chain cannot be built")]
    AwsCredentials(#[source] Box<ChainError>),
    #[error("the budget services cannot be built")]
    Budget(#[source] Box<BudgetServicesError>),
    #[error("the shared memory and Redis cache cannot be built")]
    Cache(#[source] Box<BackendError>),
    #[error("the startup litellm settings the config fields read cannot be resolved")]
    Settings(#[source] Box<EnvError>),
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
    audit_events: AuditEventsSettings,
    block_unpriced: bool,
}

struct Derived {
    aws_credentials: AwsCredentialChain,
    cache: Arc<DualCache<LocalMemoryOps>>,
    tool_calls: Arc<ToolCallStore>,
    router_views: Arc<RouterViews>,
    agents: Arc<SharedAgents>,
    budget: Arc<BudgetServices>,
    audit: Arc<Parts>,
    settings: SettingsPorts,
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
        model_cost: Arc::clone(&values.model_cost),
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
    let (audit, ports) = audit_and_settings(values)?;
    let handle = Arc::clone(&startup.router);
    Ok(Derived {
        aws_credentials,
        cache: Arc::new(cache),
        tool_calls: Arc::clone(&startup.tool_calls),
        router_views: Arc::new(RouterViews { handle }),
        agents: Arc::new(agents),
        budget: budget.services,
        audit,
        settings: ports,
    })
}

// the one audit pipeline on the server's tracker, then the settings ports whose config audit rows go through its sink
fn audit_and_settings(
    values: &SharedValues,
) -> Result<(Arc<Parts>, SettingsPorts), SharedStateError> {
    let audit = Arc::new(Parts::build(
        &values.audit_events,
        values.startup.db.as_ref(),
        &values.startup.audit,
        values.tasks.clone(),
    ));
    let settings = settings_ports(
        &values.startup,
        &values.environment,
        &audit.sink,
        values.block_unpriced,
    )
    .map_err(|source| SharedStateError::Settings(Box::new(source)))?;
    Ok((audit, settings))
}

#[expect(clippy::too_many_lines, reason = "one line per Shared field")]
fn assemble(values: SharedValues, derived: Derived) -> Shared {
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
        anthropic_catalogs: Arc::default(),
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
        db_reconnect: values.startup.db_reconnect,
        routed_db: values.startup.routed_db,
        lookup_stalls: Arc::new(tracker()),
        redis: values.startup.redis,
        model_sync: values.startup.model_sync,
        config_sync: values.startup.config_sync,
        cli: values.startup.cli,
        auth_cache: values.startup.auth_cache,
        cache: derived.cache,
        tool_calls: derived.tool_calls,
        response_cache: values.startup.cache.slot,
        cache_reinit: values.startup.cache.reinit,
        cache_settings: values.startup.cache.settings,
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
        roi: values.startup.roi,
        roi_gateway: Arc::default(),
        spend_runtime: values.startup.spend_runtime,
        failure_alerts: values.startup.failure_alerts,
        spend_counter_cache: values.startup.spend_counter_cache,
        proxy_config: values.startup.proxy_config,
        prompts: values.startup.prompts,
        agents: derived.agents,
        mcp_registry: values.startup.mcp_registry,
        vector_stores: values.startup.vector_stores,
        budget: derived.budget,
        general_settings: derived.settings.general_settings,
        cost_settings: derived.settings.cost_settings,
        setting_publisher: derived.settings.setting_publisher,
        audit: derived.audit,
        trace_receiver: values.startup.trace_receiver,
        trace_exporters: None,
        pass_through_logging: OnceLock::new(),
        mcp_area: OnceLock::new(),
        router_completion: OnceLock::new(),
        chat_calls: ChatCallsSlot::default(),
        router_calls: OnceLock::new(),
        strategies: values.startup.strategies,
        spend_logs_row_count: values.startup.spend_logs_row_count,
        sso: OnceLock::new(),
    }
}

pub async fn shared_from_startup(
    config: &Config,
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
        audit_events: config.sections.audit_events.clone(),
        block_unpriced: config.sections.auth_common_checks.block_unpriced,
    };
    let derived = derive(&values)?;
    Ok(Arc::new(assemble(values, derived)))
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
        audit_events: config.sections.audit_events.clone(),
        block_unpriced: config.sections.auth_common_checks.block_unpriced,
    };
    let derived = derive(&values)?;
    Ok(Arc::new(assemble(values, derived)))
}
