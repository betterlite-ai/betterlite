use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::auth_cache::Settings as AuthCacheSettings;
use betterlite_config::sections::health_readiness::Settings as HealthReadinessSettings;
use betterlite_config::sections::redis_failure_policy::Settings as RedisFailureSettings;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_env::EnvError;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::source::{CatalogProvenance, CatalogStore};
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_redact::error::RedactionError;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_router::redis_failure_policy::Settings as FailureSettings;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use betterlite_server_ops::policy_runtime::PolicyRuntime;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use betterlite_server_ops::server_registries::mcp::error::McpRegistryError;
use betterlite_server_ops::server_registries::mcp::{McpRegistry, McpRegistryInputs};
use chrono::Utc;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::StartupOutputs;
use super::model_sync_offline::ModelSyncOfflineError;
use crate::admission_control::in_flight::InFlightRequests;
use crate::budget_services::error::BudgetServicesError;
use crate::budget_services::production::counter_cache;
use crate::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingError, ProxyLoggingParts};
use crate::proxy_router::handle::RouterHandle;
use crate::routing::routing_value_store::wall_clock;
use crate::shared_ports::cache::{CacheAttachTargets, CacheRuntime, CacheRuntimeEnv};
use crate::state::end_user_identity::production_cache;
use crate::state::shared::offline::{self, OfflineError};
use crate::state::shared::{
    CacheEvents, SharedCli, SharedConfigSync, SharedGuardrails, SharedModelSync, SharedRedis,
};

// LiteLLM's MAX_CALLBACKS default, the capacity of every callback list
const MAX_CALLBACKS: usize = 100;

type MemoryAuthCache = Arc<AuthCache<DualCache<LocalMemoryOps>>>;

#[derive(Debug, Error)]
pub enum InMemoryError {
    #[error("the in-memory key cache could not be built")]
    AuthCache,
    #[error(transparent)]
    SpendCache(#[from] BudgetServicesError),
    #[error(transparent)]
    ProxyPolicy(#[from] EnvError),
    #[error(transparent)]
    Client(#[from] HttpError),
    #[error(transparent)]
    Logging(#[from] ProxyLoggingError),
    #[error("the in-memory guardrails could not be built: {0}")]
    Guardrails(#[source] Box<OfflineError>),
    #[error(transparent)]
    ModelSync(#[from] ModelSyncOfflineError),
    #[error("the in-memory tool call store could not be built")]
    ToolCalls(#[from] RedactionError),
    #[error("the in-memory config could not be loaded")]
    Config(#[source] Box<ConfigError>),
    #[error("the in-memory MCP registry could not be built")]
    McpRegistry(#[source] Box<McpRegistryError>),
}

// what in_memory takes from the cache, logging and reload values start makes
struct MemoryValues {
    redis: SharedRedis,
    services: ClientServices,
    auth_cache: MemoryAuthCache,
    spend_counter_cache: Arc<DualCache<LocalMemoryOps>>,
    router: Arc<RouterHandle>,
    cache: CacheRuntime,
    prometheus_registry: Arc<CollectorRegistry>,
    in_flight: Arc<InFlightRequests>,
    shutdown: Arc<ShutdownState>,
    cache_writes: Arc<CacheWriteTracker>,
    periodic_reloads: Arc<PeriodicReloads>,
}

// the values that are built over the one outbound client
struct ClientServices {
    model_sync: SharedModelSync,
    live_secrets: LiveSecrets,
    jwt_signer: Arc<JwtSignerSlot>,
    guards: SharedGuardrails,
    policies: Arc<PolicyRuntime>,
    proxy_logging: Arc<ProxyLogging>,
    tool_calls: Arc<ToolCallStore>,
    mcp_registry: Arc<McpRegistry>,
}

impl StartupOutputs {
    // what start makes, built without a database, Redis or config, over the store of the executor it serves
    #[expect(clippy::too_many_lines, reason = "one line per StartupOutputs field")]
    pub fn in_memory(model_cost: &Arc<CatalogStore>) -> Result<Self, InMemoryError> {
        memory_values(model_cost).map(|values| Self {
            db: None,
            routed_db: None,
            redis: values.redis,
            model_sync: values.services.model_sync,
            config_sync: SharedConfigSync::offline(),
            cli: SharedCli::default(),
            auth_cache: values.auth_cache,
            response_cache: values.cache.slot,
            cache_reinit: values.cache.reinit,
            cache_settings: values.cache.settings,
            cache_writes: values.cache_writes,
            secrets: Arc::clone(&values.services.live_secrets.lookup),
            plugins: Arc::default(),
            jwt_signer: values.services.jwt_signer,
            guardrails: values.services.guards,
            policies: values.services.policies,
            proxy_logging: values.services.proxy_logging,
            callbacks: Arc::new(RwLock::new(CallbackRegistry::new(MAX_CALLBACKS))),
            router: values.router,
            credentials: Arc::default(),
            periodic_reloads: values.periodic_reloads,
            model_reconcile_lock: ModelReconcileLock::default(),
            gateway_requests: Arc::default(),
            vantage_loggers: Arc::default(),
            spend_producer: Arc::default(),
            spend_runtime: Arc::default(),
            failure_alerts: Arc::default(),
            spend_counter_cache: values.spend_counter_cache,
            proxy_config: Arc::new(ProxyConfigState::new(PathBuf::new(), false)),
            prompts: Arc::default(),
            agents: Arc::default(),
            mcp_registry: values.services.mcp_registry,
            vector_stores: Arc::default(),
            python_hooks: Arc::new(PythonHooks::new(None)),
            prometheus_registry: values.prometheus_registry,
            in_flight: values.in_flight,
            shutdown: values.shutdown,
            live_secrets: values.services.live_secrets,
            tool_calls: values.services.tool_calls,
            spend_logs_row_count: Arc::new(|| 0_i64),
        })
    }
}

fn memory_values(model_cost: &Arc<CatalogStore>) -> Result<MemoryValues, InMemoryError> {
    let auth_cache =
        production_cache(&AuthCacheSettings::default()).ok_or(InMemoryError::AuthCache)?;
    let spend_counter_cache = counter_cache(wall_clock())?;
    let router = Arc::new(RouterHandle::new(None));
    let factory = Arc::new(LiveClientFactory::new(None));
    let cache = cache_runtime(&factory, &router, &spend_counter_cache, &auth_cache)?;
    let prometheus_registry = Arc::new(CollectorRegistry::default());
    let in_flight = Arc::new(InFlightRequests::new(Arc::clone(&prometheus_registry)));
    let counter: Arc<dyn InFlightCounter> = Arc::<InFlightRequests>::clone(&in_flight);
    let drain = HealthReadinessSettings::default().graceful_shutdown_timeout;
    let reloads = PeriodicReloads::new(&CatalogProvenance::default(), Utc::now());
    Ok(MemoryValues {
        redis: SharedRedis {
            factory,
            usage: None,
            buffer: None,
        },
        services: client_services(&auth_cache, model_cost)?,
        auth_cache,
        spend_counter_cache,
        router,
        cache,
        prometheus_registry,
        in_flight,
        shutdown: Arc::new(ShutdownState::new(counter, drain)),
        cache_writes: Arc::new(CacheWriteTracker {
            tasks: TaskTracker::new(),
            cancellation: CancellationToken::new(),
        }),
        periodic_reloads: Arc::new(reloads),
    })
}

fn client_services(
    auth_cache: &MemoryAuthCache,
    model_cost: &Arc<CatalogStore>,
) -> Result<ClientServices, InMemoryError> {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())?;
    let client = ProxiedClient::outbound(&Arc::new(policy))?;
    let proxy_logging = Arc::new(memory_logging(auth_cache, client.clone())?);
    let secrets = Arc::new(SecretLookup::environment_only());
    let jwt_signer = Arc::new(JwtSignerSlot::new());
    let (tool_calls, guards) =
        memory_guardrails(client.clone(), &proxy_logging, &secrets, &jwt_signer)?;
    Ok(ClientServices {
        model_sync: SharedModelSync::offline(&client, model_cost)?,
        mcp_registry: memory_mcp(&client)?,
        policies: Arc::new(PolicyRuntime::new(Arc::clone(&guards.runtime), None)),
        live_secrets: LiveSecrets {
            lookup: secrets,
            environment: Arc::default(),
        },
        jwt_signer,
        guards,
        proxy_logging,
        tool_calls,
    })
}

fn memory_guardrails(
    client: ProxiedClient,
    logging: &ProxyLogging,
    secrets: &Arc<SecretLookup>,
    jwt_signer: &Arc<JwtSignerSlot>,
) -> Result<(Arc<ToolCallStore>, SharedGuardrails), InMemoryError> {
    let tool_calls = Arc::new(ToolCallStore::new(wall_clock())?);
    let guards = offline::guardrails(client, logging, secrets, jwt_signer, &tool_calls)
        .map_err(|source| InMemoryError::Guardrails(Box::new(source)))?;
    Ok((tool_calls, guards))
}

// the response cache runtime start builds, here with no cache configured and no Redis to attach
fn cache_runtime(
    factory: &Arc<LiveClientFactory>,
    router: &Arc<RouterHandle>,
    spend_counter: &Arc<DualCache<LocalMemoryOps>>,
    auth: &MemoryAuthCache,
) -> Result<CacheRuntime, InMemoryError> {
    let attach = CacheAttachTargets {
        spend_counter: Arc::<DualCache<LocalMemoryOps>>::clone(spend_counter),
        cli_sso: counter_cache(wall_clock())?,
        config: counter_cache(wall_clock())?,
        auth: Arc::<AuthCache<DualCache<LocalMemoryOps>>>::clone(auth),
    };
    let wiring = RedisCacheWiring {
        factory: Arc::clone(factory),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(CacheEvents(
            "the in-memory response cache's Redis call failed",
        )),
        policy: FailureSettings::from(&RedisFailureSettings::default()),
        clock: Arc::new(|| Duration::ZERO),
        default_ttl: 60,
        default_major_version: 7,
    };
    let env = CacheRuntimeEnv {
        environment: BTreeMap::new(),
        wiring: Arc::new(wiring),
        router: Arc::clone(router),
        enable_redis_auth_cache: false,
        clock: wall_clock(),
    };
    Ok(CacheRuntime::new(None, attach, env))
}

fn memory_logging(
    auth_cache: &MemoryAuthCache,
    client: ProxiedClient,
) -> Result<ProxyLogging, InMemoryError> {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let parts = ProxyLoggingParts::new(
        Arc::new(environment),
        client,
        wall_clock(),
        TaskTracker::new(),
    );
    // premium_user is false in open-source LiteLLM
    Ok(ProxyLogging::new(Arc::clone(auth_cache), false, parts)?)
}

// the one MCP registry start makes, here over an empty config with no database
fn memory_mcp(client: &ProxiedClient) -> Result<Arc<McpRegistry>, InMemoryError> {
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load("{}")
    .map_err(|source| InMemoryError::Config(Box::new(source)))?;
    let registry = McpRegistry::new(McpRegistryInputs {
        config: &config,
        db: None,
        http: Arc::new(client.clone()),
        environment: &lookup,
        tasks: TaskTracker::new(),
    })
    .map_err(|source| InMemoryError::McpRegistry(Box::new(source)))?;
    Ok(Arc::new(registry))
}
