use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_billing::active_recorder::ActiveRecorderRegistry;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_logging::metrics_cleanup::{CleanupError, mark_dead_workers};
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::health_readiness::shutdown_state::ShutdownState;
use betterlite_server::shared_ports::cache::CacheRuntime;
use betterlite_server::spend::runtime::SpendRuntime;
use betterlite_server::spend::startup::SpendProducerHandle;
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server_ops::database_startup::native::Running;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::background_jobs::ModelInfoRefresh;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::LifespanInputs;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::config_source::{self, ConfigSource};
use crate::lifespan::error::LifespanError;
use crate::lifespan::initialize;
use crate::lifespan::ports::TracingSession;
use crate::proxy_state::ProxyState;
use crate::startup_checks::database_steps::OpenDatabase;
use crate::startup_checks::database_steps::lifecycle::DatabaseLifecycle;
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
pub struct Started {
    pub database: bool,
    pub model_info: Option<ModelInfoRefresh>,
    pub tracing: Option<Box<dyn TracingSession>>,
    pub prometheus_directory: Option<PathBuf>,
    pub auth_cache: Arc<GatewayAuthCache>,
    pub failure_alerts: Arc<DbFailureAlerts>,
    pub database_handle: Option<DatabaseHandle>,
    pub running: Option<Running>,
    pub lifecycle: Option<DatabaseLifecycle>,
    pub proxy_state: Option<Arc<ProxyState>>,
    pub agents: Arc<AgentRegistry>,
    pub jwt_handler: JwtHandler,
    pub tasks: TaskTracker,
    pub health_cancel: CancellationToken,
    pub usage_redis: Option<Arc<RedisCache>>,
    pub buffer_redis: Option<Arc<RedisCache>>,
    pub scheduler: Option<ProxyScheduler>,
    pub shutdown_state: Arc<ShutdownState>,
    pub gateway_requests: Arc<GatewayRequestAccumulator>,
    pub cache_writes: CacheWriteTracker,
    pub cache_runtime: Option<Arc<CacheRuntime>>,
    pub deployment_sync: Option<Arc<DeploymentSync>>,
    pub spend_producer: Option<Arc<SpendProducerHandle>>,
    pub spend_runtime: Option<Arc<SpendRuntime>>,
    pub billing_registry: Option<Arc<ActiveRecorderRegistry>>,
    pub environment: BTreeMap<String, String>,
}

pub async fn run(inputs: &mut LifespanInputs) -> Result<Started, LifespanError> {
    let mut runner = Runner { inputs };
    let prometheus_directory = prometheus_directory(&runner.inputs.environment);
    runner.early(prometheus_directory.as_deref()).await?;
    let config_path = runner.configuration().await?;
    runner
        .inputs
        .startup
        .configure_timezones(&runner.inputs.config)?;
    let tasks = TaskTracker::new();
    let health_cancel = CancellationToken::new();
    runner
        .inputs
        .startup
        .configure_runtime(tasks.clone(), health_cancel.clone());
    let auth_cache = match GatewayAuthCache::build(&runner.inputs.config.sections.auth_cache) {
        Ok(built) => Arc::new(built),
        Err(error) => {
            runner::stop_tracked(&tasks, &health_cancel).await;
            return Err(error);
        }
    };
    if let Err(error) = boot::run(&mut runner, config_path.as_deref()).await {
        runner::stop_tracked(&tasks, &health_cancel).await;
        return Err(error);
    }
    let startup = Arc::clone(&runner.inputs.startup);
    let config = &runner.inputs.config;
    let failure_alerts = Arc::new(DbFailureAlerts::default());
    let agents = Arc::new(AgentRegistry::default());
    let lookup = SecretLookup::environment_only();
    let opened = match runner.database(&lookup, Arc::clone(&failure_alerts)).await {
        Ok(opened) => opened,
        Err(error) => {
            runner::stop_tracked(&tasks, &health_cancel).await;
            return Err(error);
        }
    };
    if let Some(open) = &opened {
        if let Err(error) = startup.migrations(&open.handle, config).await {
            runner::stop_tracked(&tasks, &health_cancel).await;
            if let Some(open) = opened {
                runner::close_opened(open).await;
            }
            return Err(LifespanError::from(error));
        }
        migrations::run(startup.as_ref(), &open.handle, Arc::clone(&agents)).await;
    }
    let upstream = runner::Upstream {
        runner: &runner,
        prometheus_directory,
        auth_cache,
        failure_alerts,
        agents,
        lookup: &lookup,
        opened,
        tasks,
        health_cancel,
    };
    upstream.finish().await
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
    ) -> Result<Option<OpenDatabase>, LifespanError> {
        if !self.inputs.environment.contains_key(DATABASE_URL) {
            return Ok(None);
        }
        Ok(self
            .inputs
            .startup
            .database_setup(
                &self.inputs.config,
                &self.inputs.environment,
                lookup,
                alerts,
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
