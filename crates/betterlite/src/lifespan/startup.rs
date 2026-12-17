use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::ui_settings::HEALTH_DETAILS_SETTING;
use betterlite_db::database_replica::availability::Availability;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_logging::metrics_cleanup::{CleanupError, mark_dead_workers};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_prometheus::multiprocess::writer::MultiProcessWriter;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::admission_control::in_flight::InFlightRequests;
use betterlite_server::credentials::registry::CredentialRegistry;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::proxy_logging::state::{ProxyLogging, ProxyLoggingParts};
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::shared_ports::cache::CacheAttachTargets;
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::coord_redis_boot::attach::CLI_SSO_SESSION_TTL_SECONDS;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use betterlite_server_ops::redis_cloud_auth::production::production_cloud_redis_auth;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use tokio::sync::RwLock as AsyncRwLock;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::lifespan::LifespanInputs;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::config_load::{environment::resolve_environment, secrets::bootstrap_secrets};
use crate::lifespan::config_source::{self, ConfigSource};
use crate::lifespan::error::LifespanError;
use crate::lifespan::initialize;
use crate::lifespan::ports::{ServeError, TracingSession};
use crate::proxy_state::ProxyState;
use crate::startup_checks::database_steps::OpenDatabase;
use crate::verbose_levels::plan_verbose_levels;

pub mod boot;
pub mod filter;
pub mod migrations;
pub mod redis;
mod runner;

const PROMETHEUS_DIR: &str = "PROMETHEUS_MULTIPROC_DIR";
const STARTUP_HOOKS: &str = "LITELLM_WORKER_STARTUP_HOOKS";
const DATABASE_URL: &str = "DATABASE_URL";
const LITELLM_LOG: &str = "LITELLM_LOG";

// What startup built that serving and shutdown need to know about
pub use crate::lifespan::started::Started;

pub struct Startup {
    pub started: Started,
    pub chat: ChatExecutor,
}

pub async fn start(inputs: &mut LifespanInputs) -> Result<Startup, LifespanError> {
    let mut runner = Runner { inputs };
    let tasks = TaskTracker::new();
    let health_cancel = CancellationToken::new();
    let proxy_state = Arc::new(ProxyState::default());
    let availability = Arc::new(Availability::default());
    let store_slot = Arc::new(std::sync::OnceLock::new());
    let failure_alerts = Arc::new(DbFailureAlerts::default());
    let cache_clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    });
    let spend_counter_cache =
        betterlite_server::budget_services::production::counter_cache(Arc::clone(&cache_clock))
            .map_err(|error| crate::lifespan::error::StepError::new("counter_cache", error))?;
    let cli_sso_memory = LocalMemoryOps::new(1024_i64, Arc::clone(&cache_clock))
        .map_err(|error| crate::lifespan::error::StepError::new("cli_sso_cache", error))?;
    let cli_sso_cache = Arc::new(DualCache::new(
        Arc::new(cli_sso_memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(CLI_SSO_SESSION_TTL_SECONDS),
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    ));
    runner
        .inputs
        .startup
        .configure_runtime(tasks.clone(), health_cancel.clone());
    let prometheus_directory = prometheus_directory(&runner.inputs.environment);
    runner.early(prometheus_directory.as_deref()).await?;
    let config_path = runner.configuration().await?;
    let secrets = bootstrap_secrets(
        &runner.inputs.config,
        config_path.as_deref().map(Path::new),
        &runner.inputs.environment,
    )?;
    let environment = resolve_environment(
        &runner.inputs.config,
        &runner.inputs.environment,
        secrets.as_ref(),
    )
    .await?;
    runner.inputs.environment = environment.lock().await.clone();
    let random = StdRng::try_from_rng(&mut SysRng)
        .map_err(|_error| LifespanError::Serve(ServeError::Random))?;
    let chat = chat_executor(&runner.inputs.config, &runner.inputs.environment, random)
        .map_err(ServeError::ChatSetup)?;
    let redis_auth = production_cloud_redis_auth(
        &runner.inputs.config,
        &runner.inputs.environment,
        chat.client.clone(),
    )
    .await?;
    let redis_factory = Arc::new(LiveClientFactory::new(redis_auth));
    let (cfg, startup) = (&mut runner.inputs.config, &runner.inputs.startup);
    if let Some(ConfigValue::Text(raw)) = cfg.document.general_settings.get(HEALTH_DETAILS_SETTING)
        && let Some(name) = raw.strip_prefix("os.environ/")
    {
        let text = runner.inputs.environment.get(name);
        let details = betterlite_env::flag(name, text.map_or("", String::as_str))?;
        cfg.sections.health_readiness.allow_public_details = details.unwrap_or(false);
    }
    startup.configure_timezones(cfg).await?;
    let auth_cache = Arc::new(GatewayAuthCache::build_shared(&cfg.sections.auth_cache)?);
    let proxy_logging = Arc::new(
        ProxyLogging::new(
            Arc::clone(&auth_cache.cache),
            false,
            ProxyLoggingParts::new(
                Arc::new(runner.inputs.environment.clone()),
                chat.client.clone(),
                Arc::clone(&cache_clock),
                tasks.clone(),
            ),
        )
        .map_err(|error| crate::lifespan::error::StepError::new("proxy_logging", error))?,
    );
    let router = Arc::new(RouterHandle::new(None));
    let callbacks = Arc::new(AsyncRwLock::new(CallbackRegistry::new(
        runner
            .inputs
            .config
            .sections
            .callback_settings
            .max_callbacks,
    )));
    let plugins = Arc::new(PluginRegistry::default());
    let credentials = Arc::new(CredentialRegistry::default());
    let jwt_signer = Arc::new(JwtSignerSlot::new());
    let prompts = Arc::new(AsyncRwLock::new(InMemoryPromptRegistry::default()));
    let python_hooks = Arc::clone(&runner.inputs.python_hooks);
    let prometheus_registry = prometheus_registry(prometheus_directory.as_deref())?;
    let in_flight = Arc::new(InFlightRequests::new(Arc::clone(&prometheus_registry)));
    let shutdown_state = Arc::new(ShutdownState::new(
        Arc::clone(&in_flight),
        runner
            .inputs
            .config
            .sections
            .health_readiness
            .graceful_shutdown_timeout,
    ));
    let sync_values = crate::lifespan::sync_wiring::values::sync_values(
        &cfg.general_settings,
        cfg.sections.config_param_cache.clone(),
        Arc::clone(&cache_clock),
    )?;
    let cache_targets = Arc::new(CacheAttachTargets {
        spend_counter: Arc::clone(&spend_counter_cache),
        cli_sso: Arc::clone(&cli_sso_cache),
        config: Arc::clone(&sync_values.config_cache),
        auth: Arc::clone(&auth_cache.cache),
    });
    runner
        .inputs
        .startup
        .install_cache_inputs(Arc::clone(&cache_targets), None);
    if let Err(error) = boot::run(&mut runner, config_path.as_deref()).await {
        runner::stop_tracked(&tasks, &health_cancel).await;
        return Err(error);
    }
    let database = runner::connect_database(
        &runner,
        &tasks,
        &health_cancel,
        Arc::clone(&secrets),
        Arc::clone(&proxy_state),
        Arc::clone(&availability),
        Arc::clone(&store_slot),
        Arc::clone(&failure_alerts),
    )
    .await?;
    let upstream = runner::Upstream {
        runner: &mut runner,
        prometheus_directory,
        auth_cache,
        proxy_logging,
        prometheus_registry,
        in_flight,
        shutdown_state,
        callbacks,
        plugins,
        credentials,
        jwt_signer,
        prompts,
        python_hooks,
        failure_alerts: database.failure_alerts,
        agents: database.agents,
        lookup: Arc::clone(&database.lookup),
        opened: database.opened,
        tasks,
        health_cancel,
        secrets,
        environment,
        proxy_state: database.proxy_state,
        availability: database.availability,
        store_slot: database.store_slot,
        spend_counter_cache,
        cli_sso_cache,
        redis_factory,
        sync_values,
        router,
        cache_clock,
        cache_targets,
    };
    upstream.finish(chat).await
}

pub async fn run(inputs: &mut LifespanInputs) -> Result<Started, LifespanError> {
    start(inputs).await.map(|startup| startup.started)
}

struct Runner<'inputs> {
    inputs: &'inputs mut LifespanInputs,
}

impl Runner<'_> {
    async fn early(&self, prometheus_directory: Option<&Path>) -> Result<(), LifespanError> {
        self.apply_verbose_levels();
        if let Some(directory) = prometheus_directory {
            match mark_dead_workers(directory, process::id()) {
                Ok(_) => {}
                Err(CleanupError::List { path, source }) => {
                    tracing::warn!(
                        "Failed to clean the Prometheus multiprocess folder {}: {source}",
                        path.display()
                    );
                }
                Err(error @ CleanupError::MarkDead { .. }) => {
                    return Err(LifespanError::PrometheusCleanup { source: error });
                }
            }
        }
        self.startup_hooks().await
    }

    fn apply_verbose_levels(&self) {
        let worker_config = self
            .inputs
            .environment
            .get(config_source::WORKER_CONFIG_VARIABLE)
            .map(String::as_str);
        let is_file = worker_config.is_some_and(|raw| Path::new(raw).is_file());
        let litellm_log = self
            .inputs
            .environment
            .get(LITELLM_LOG)
            .map_or("", String::as_str);
        let plan =
            plan_verbose_levels(worker_config, is_file, litellm_log, &mut |message: &str| {
                tracing::warn!("{message}");
            });
        self.inputs.startup.apply_verbose_levels(plan);
    }

    async fn startup_hooks(&self) -> Result<(), LifespanError> {
        let Some(raw) = self.inputs.environment.get(STARTUP_HOOKS) else {
            return Ok(());
        };
        let specs: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|spec| !spec.is_empty())
            .map(str::to_owned)
            .collect();
        if specs.is_empty() {
            return Ok(());
        }
        let Some(port) = self.inputs.startup_hooks.as_ref() else {
            return Err(LifespanError::StartupHooksNeedPython);
        };
        port.run(&specs).await?;
        Ok(())
    }

    // proxy_startup_event's config source branch, initialize included
    async fn configuration(&mut self) -> Result<Option<String>, LifespanError> {
        if let Some(text) = config_source::redact_worker_config(
            self.inputs
                .environment
                .get(config_source::WORKER_CONFIG_VARIABLE)
                .map(String::as_str),
        ) {
            tracing::debug!("worker_config: {text}");
        } else {
            tracing::debug!("worker_config: None");
        }
        match config_source::resolve(&self.inputs.environment)? {
            ConfigSource::ConfigFile(path) | ConfigSource::WorkerFile(path) => {
                self.load_config_file(path)
            }
            ConfigSource::Bucket => Err(LifespanError::NotBuilt {
                feature: "LITELLM_CONFIG_BUCKET_NAME",
            }),
            ConfigSource::WorkerObject(values) => {
                initialize::run(
                    &mut self.inputs.config,
                    &mut self.inputs.environment,
                    &values,
                    &mut *self.inputs.output,
                    self.inputs.startup.as_ref(),
                )
                .await
            }
            ConfigSource::None => Ok(None),
        }
    }

    fn load_config_file(&mut self, path: String) -> Result<Option<String>, LifespanError> {
        let loaded = config_source::load(&path, &self.inputs.environment)?;
        self.inputs.config = loaded;
        Ok(Some(path))
    }

    async fn database(
        &self,
        lookup: &SecretLookup,
        alerts: Arc<DbFailureAlerts>,
        state: Arc<ProxyState>,
        availability: Arc<Availability>,
    ) -> Result<Option<OpenDatabase>, LifespanError> {
        if !self.inputs.environment.contains_key(DATABASE_URL) {
            return Ok(None);
        }
        let inputs = &*self.inputs;
        Ok(inputs
            .startup
            .database_setup(
                &inputs.config,
                &inputs.environment,
                lookup,
                alerts,
                state,
                availability,
            )
            .await?)
    }

    async fn semantic_filter(&self) -> Result<(), LifespanError> {
        let block = filter::block(&self.inputs.config);
        if !filter::enabled(block) {
            return Ok(());
        }
        let Some(port) = self.inputs.semantic_filter.as_ref() else {
            return Err(LifespanError::NotBuilt {
                feature: "mcp_semantic_tool_filter",
            });
        };
        port.run(block, self.inputs.semantic_filter_router.as_ref())
            .await;
        Ok(())
    }

    // manage_tracing: only when general_settings.tracing.store is clickhouse
    async fn tracing(&self) -> Result<Option<Box<dyn TracingSession>>, LifespanError> {
        if !self.inputs.config.sections.agent_tracing.enabled {
            return Ok(None);
        }
        Ok(self.inputs.startup.start_tracing().await?)
    }
}

fn prometheus_directory(environment: &BTreeMap<String, String>) -> Option<PathBuf> {
    environment
        .get(PROMETHEUS_DIR)
        .filter(|directory| !directory.is_empty())
        .map(PathBuf::from)
}

fn prometheus_registry(directory: Option<&Path>) -> Result<Arc<CollectorRegistry>, LifespanError> {
    let Some(directory) = directory else {
        return Ok(Arc::new(CollectorRegistry::default()));
    };
    let writer = MultiProcessWriter::new(directory.to_path_buf(), process::id())
        .map_err(|source| LifespanError::Multiprocess { source })?;
    Ok(Arc::new(CollectorRegistry::multiprocess(writer)))
}
