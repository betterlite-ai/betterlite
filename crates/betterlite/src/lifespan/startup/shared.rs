use std::path::Path;
use std::sync::{Arc, RwLock};

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::ui_settings::HEALTH_DETAILS_SETTING;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::model_catalog_fetch::HttpFetch;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::reload::CatalogService;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::admission_control::in_flight::InFlightRequests;
use betterlite_server::app::admin::roi::RoiSlot;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::proxy_logging::state::{ProxyLogging, ProxyLoggingParts};
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::routing::routing_value_store::wall_clock;
use betterlite_server::server::chat_setup::chat_executor_over;
use betterlite_server::server::chat_setup::legacy_providers::LegacyProviders;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::credentials::registry::CredentialRegistry;
use betterlite_server_ops::periodic_reloads::sources::catalog_service;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use betterlite_server_ops::redis_cloud_auth::production::production_cloud_redis_auth;
use betterlite_server_spend::finops::vantage::store::VantageLoggers;
use chrono::Utc;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use tokio::sync::Mutex as AsyncMutex;

use super::first::First;
use super::{Runner, prometheus_registry};
use crate::lifespan::LifespanInputs;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::config_load::{environment::resolve_environment, secrets::bootstrap_secrets};
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::ports::{Env, ServeError};

// what startup makes once after the environment resolves, before load_config's steps read it
pub(super) struct Shared {
    pub(super) reloads: Arc<PeriodicReloads>,
    pub(super) secrets: Arc<SecretLookup>,
    pub(super) environment: Arc<AsyncMutex<Env>>,
    // the one get_secret reader over the manager bootstrap_secrets installed and the map the overlay writes
    pub(super) live_secrets: LiveSecrets,
    pub(super) redis_factory: Arc<LiveClientFactory>,
    pub(super) auth_cache: Arc<GatewayAuthCache>,
    pub(super) proxy_logging: Arc<ProxyLogging>,
    pub(super) router: Arc<RouterHandle>,
    pub(super) callbacks: Arc<RwLock<CallbackRegistry>>,
    pub(super) plugins: Arc<PluginRegistry>,
    pub(super) credentials: Arc<CredentialRegistry>,
    pub(super) jwt_signer: Arc<JwtSignerSlot>,
    pub(super) python_hooks: Arc<PythonHooks>,
    pub(super) legacy_providers: Arc<LegacyProviders>,
    pub(super) prometheus_registry: Arc<CollectorRegistry>,
    pub(super) in_flight: Arc<InFlightRequests>,
    pub(super) shutdown: Arc<ShutdownState>,
    pub(super) gateway_requests: Arc<GatewayRequestAccumulator>,
    pub(super) model_reconcile_lock: ModelReconcileLock,
    pub(super) vantage_loggers: Arc<VantageLoggers>,
    pub(super) tool_calls: Arc<ToolCallStore>,
    // empty until mount_roi runs inside server::run, after the RoiScheduledSync step gave it to the refresh job
    pub(super) roi: Arc<RoiSlot>,
}

pub(super) struct Resolved {
    pub(super) secrets: Arc<SecretLookup>,
    pub(super) environment: Arc<AsyncMutex<Env>>,
    // the one get_secret reader over the two Arcs above; the Redis credential choice and the startup Shared read through it
    pub(super) live_secrets: LiveSecrets,
    // get_config resolves the file's os.environ/ references before environment_variables applies
    pub(super) references: Env,
    pub(super) chat: ChatExecutor,
    // the custom_provider_map handlers, imported once over the overlaid environment
    pub(super) legacy_providers: Arc<LegacyProviders>,
    pub(super) redis_factory: Arc<LiveClientFactory>,
    pub(super) aws: AwsCredentialChain,
    // the one cost map service the executor, Shared and the periodic check share, and the fetch it was seeded through
    pub(super) cost_map: Arc<CatalogService>,
    pub(super) fetch: Arc<HttpFetch>,
}

// bootstrap_secrets and the env overlay, then the cost map seed, the one executor over its store, the Redis factory and the AWS chain
pub(super) async fn resolve(
    runner: &mut Runner<'_>,
    config_path: Option<&str>,
) -> Result<Resolved, LifespanError> {
    let inputs = &mut *runner.inputs;
    let secrets = bootstrap_secrets(
        Arc::clone(&runner.secrets),
        &inputs.config,
        config_path.map(Path::new),
        &inputs.environment,
        &inputs.python_hooks,
    )?;
    let environment =
        resolve_environment(&inputs.config, &inputs.environment, secrets.as_ref()).await?;
    let references = inputs.environment.clone();
    inputs.environment = environment.lock().await.clone();
    let executor = seeded_executor(inputs, &secrets).await?;
    let live_secrets = LiveSecrets {
        lookup: Arc::clone(&secrets),
        environment: Arc::clone(&environment),
    };
    let redis_factory = cloud_redis_factory(inputs, &live_secrets, &executor.chat).await?;
    Ok(Resolved {
        secrets,
        environment,
        live_secrets,
        references,
        chat: executor.chat,
        legacy_providers: executor.legacy_providers,
        redis_factory,
        aws: executor.aws,
        cost_map: executor.cost_map,
        fetch: executor.fetch,
    })
}

// the one executor over the seeded cost map store, the custom_provider_map handlers over its deployments and the AWS chain over its client
struct SeededExecutor {
    chat: ChatExecutor,
    legacy_providers: Arc<LegacyProviders>,
    aws: AwsCredentialChain,
    cost_map: Arc<CatalogService>,
    fetch: Arc<HttpFetch>,
}

// LiteLLM's import-time load: one service over a fresh store, seeded through the port before the executor resolves against it
async fn seeded_executor(
    inputs: &LifespanInputs,
    secrets: &Arc<SecretLookup>,
) -> Result<SeededExecutor, LifespanError> {
    let cost_map = catalog_service(&inputs.config.sections.catalog_source, Arc::default());
    let trust = inputs.config.litellm_settings.proxy_trust;
    let fetch = HttpFetch::new(trust, &inputs.environment)
        .map(Arc::new)
        .map_err(|error| StepError::new("catalog_fetch", error))?;
    inputs.startup.seed_cost_map(&cost_map, &fetch).await?;
    let random = StdRng::try_from_rng(&mut SysRng).map_err(|_error| ServeError::Random)?;
    let model_cost = Arc::clone(&cost_map.current);
    let chat = chat_executor_over(&inputs.config, &inputs.environment, random, model_cost)
        .map_err(ServeError::ChatSetup)?;
    let legacy_providers = load_legacy_providers(inputs, &chat).await?;
    let aws = AwsCredentialChain::from_environment(
        inputs.environment.clone(),
        &chat.client,
        Arc::clone(secrets),
    )
    .map_err(|error| StepError::new("aws_credentials", error))?;
    Ok(SeededExecutor {
        chat,
        legacy_providers,
        aws,
        cost_map,
        fetch,
    })
}

// the Redis client factory over the cloud credential source, read through get_secret over the executor's client
async fn cloud_redis_factory(
    inputs: &LifespanInputs,
    live_secrets: &LiveSecrets,
    chat: &ChatExecutor,
) -> Result<Arc<LiveClientFactory>, LifespanError> {
    let client = chat.client.clone();
    let redis_auth =
        production_cloud_redis_auth(&inputs.config, &inputs.environment, live_secrets, client)
            .await?;
    Ok(Arc::new(LiveClientFactory::new(redis_auth)))
}

pub(super) async fn settle_config(runner: &mut Runner<'_>) -> Result<(), LifespanError> {
    let inputs = &mut *runner.inputs;
    let general = &inputs.config.document.general_settings;
    if let Some(ConfigValue::Text(raw)) = general.get(HEALTH_DETAILS_SETTING)
        && let Some(name) = raw.strip_prefix("os.environ/")
    {
        let text = inputs.environment.get(name).map_or("", String::as_str);
        let details = betterlite_env::flag(name, text)?;
        inputs.config.sections.health_readiness.allow_public_details = details.unwrap_or(false);
    }
    inputs.startup.configure_timezones(&inputs.config).await?;
    Ok(())
}

pub(super) fn shared(
    runner: &Runner<'_>,
    first: &First,
    resolved: &Resolved,
    prometheus_directory: Option<&Path>,
) -> Result<Shared, LifespanError> {
    let sections = &runner.inputs.config.sections;
    let auth_cache = Arc::new(GatewayAuthCache::build_shared(&sections.auth_cache)?);
    let proxy_logging = start_proxy_logging(runner, first, resolved, &auth_cache)?;
    let max_callbacks = sections.callback_settings.max_callbacks;
    let prometheus_registry = prometheus_registry(prometheus_directory)?;
    let in_flight = Arc::new(InFlightRequests::new(Arc::clone(&prometheus_registry)));
    let drain = sections.health_readiness.graceful_shutdown_timeout;
    let counter = Arc::clone(&in_flight);
    // the periodic check starts from the seeded map's load time, as LiteLLM reads get_model_cost_map_loaded_at
    let reloads = PeriodicReloads::new(&resolved.cost_map.current.load().provenance, Utc::now());
    Ok(Shared {
        reloads: Arc::new(reloads),
        secrets: Arc::clone(&resolved.secrets),
        environment: Arc::clone(&resolved.environment),
        live_secrets: resolved.live_secrets.clone(),
        redis_factory: Arc::clone(&resolved.redis_factory),
        auth_cache,
        proxy_logging: Arc::new(proxy_logging),
        router: Arc::new(RouterHandle::new(None)),
        callbacks: Arc::new(RwLock::new(CallbackRegistry::new(max_callbacks))),
        plugins: Arc::new(PluginRegistry::default()),
        credentials: Arc::new(CredentialRegistry::default()),
        jwt_signer: Arc::new(JwtSignerSlot::new()),
        python_hooks: Arc::clone(&runner.inputs.python_hooks),
        legacy_providers: Arc::clone(&resolved.legacy_providers),
        prometheus_registry,
        shutdown: Arc::new(ShutdownState::new(counter, drain)),
        in_flight,
        gateway_requests: Arc::new(GatewayRequestAccumulator::default()),
        model_reconcile_lock: ModelReconcileLock::default(),
        vantage_loggers: Arc::new(VantageLoggers::default()),
        tool_calls: tool_call_store()?,
        roi: Arc::new(RoiSlot::new()),
    })
}

fn start_proxy_logging(
    runner: &Runner<'_>,
    first: &First,
    resolved: &Resolved,
    auth_cache: &GatewayAuthCache,
) -> Result<ProxyLogging, LifespanError> {
    let parts = ProxyLoggingParts::new(
        Arc::new(runner.inputs.environment.clone()),
        resolved.chat.client.clone(),
        Arc::clone(&first.clock),
        first.tasks.clone(),
        Arc::clone(&resolved.chat.model_cost),
    );
    // premium_user is false in open-source LiteLLM
    let logging = ProxyLogging::new(Arc::clone(&auth_cache.cache), false, parts)
        .map_err(|error| StepError::new("proxy_logging", error))?;
    Ok(logging)
}

// the one store the class ports, Shared and the routes all read
fn tool_call_store() -> Result<Arc<ToolCallStore>, LifespanError> {
    ToolCallStore::new(wall_clock())
        .map(Arc::new)
        .map_err(|source| LifespanError::ToolCalls { source })
}

// load_config imports every custom_handler while it walks litellm_settings, so a failed import stops startup
async fn load_legacy_providers(
    inputs: &LifespanInputs,
    chat: &ChatExecutor,
) -> Result<Arc<LegacyProviders>, StepError> {
    let hooks = &inputs.python_hooks;
    LegacyProviders::load(
        &inputs.config,
        &chat.deployments,
        &inputs.environment,
        hooks,
    )
    .await
    .map(Arc::new)
    .map_err(|error| StepError::new("custom_provider_map", error))
}

mod tests;
