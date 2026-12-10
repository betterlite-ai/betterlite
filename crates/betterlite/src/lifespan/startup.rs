use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;

use betterlite_logging::metrics_cleanup::{CleanupError, mark_dead_workers};
use betterlite_server::messages_call::steps::GATED_MOCK_PARAM_NAMES;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;
use rust_decimal::Decimal;

use crate::lifespan::LifespanInputs;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::config_source::{self, ConfigSource};
use crate::lifespan::error::LifespanError;
use crate::lifespan::initialize;
use crate::lifespan::ports::{StartupStep, TracingSession};
use crate::startup_checks::{transaction_buffer, warnings};
use crate::verbose_levels::plan_verbose_levels;

use self::redis::RedisSelection;

pub mod boot;
pub mod filter;
pub mod migrations;
pub mod redis;

const PROMETHEUS_DIR: &str = "PROMETHEUS_MULTIPROC_DIR";
const STARTUP_HOOKS: &str = "LITELLM_WORKER_STARTUP_HOOKS";
const DATABASE_URL: &str = "DATABASE_URL";
const LITELLM_LOG: &str = "LITELLM_LOG";

// What startup built that serving and shutdown need to know about
pub struct Started {
    pub database: bool,
    pub model_info: bool,
    pub tracing: Option<Box<dyn TracingSession>>,
    pub prometheus_directory: Option<PathBuf>,
    pub auth_cache: Arc<GatewayAuthCache>,
}

pub async fn run(inputs: &mut LifespanInputs) -> Result<Started, LifespanError> {
    let mut runner = Runner { inputs };
    let prometheus_directory = prometheus_directory(&runner.inputs.environment);
    runner.early(prometheus_directory.as_deref()).await?;
    let config_path = runner.configuration().await?;
    let auth_cache = Arc::new(GatewayAuthCache::build(
        &runner.inputs.config.sections.auth_cache,
    )?);
    boot::run(&mut runner, config_path.as_deref()).await?;
    let database = runner.database().await?;
    runner.inputs.startup.run(StartupStep::Migrations).await?;
    if database {
        migrations::run(runner.inputs.startup.as_ref()).await;
    }
    let coordination = runner.inputs.startup.coordination_settings();
    let redis = redis::select_redis(&mut runner, &coordination).await?;
    runner
        .checks(&auth_cache, &coordination, redis, database)
        .await?;
    let model_info = runner.service_steps(database).await?;
    let tracing = runner.tracing().await?;
    Ok(Started {
        database,
        model_info,
        tracing,
        prometheus_directory,
        auth_cache,
    })
}

struct Runner<'a> {
    inputs: &'a mut LifespanInputs,
}

impl Runner<'_> {
    async fn early(&mut self, prometheus_directory: Option<&Path>) -> Result<(), LifespanError> {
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

    async fn startup_hooks(&mut self) -> Result<(), LifespanError> {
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
        match config_source::redact_worker_config(
            self.inputs
                .environment
                .get(config_source::WORKER_CONFIG_VARIABLE)
                .map(String::as_str),
        ) {
            Some(text) => tracing::debug!("worker_config: {text}"),
            None => tracing::debug!("worker_config: None"),
        }
        match config_source::resolve(&self.inputs.environment)? {
            ConfigSource::ConfigFile(path) => self.load_config_file(path),
            ConfigSource::WorkerFile(path) => self.load_config_file(path),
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

    async fn database(&mut self) -> Result<bool, LifespanError> {
        if !self.inputs.environment.contains_key(DATABASE_URL) {
            return Ok(false);
        }
        Ok(self.inputs.startup.database_setup().await?)
    }

    async fn checks(
        &mut self,
        cache: &Arc<GatewayAuthCache>,
        coordination: &CoordinationGeneralSettings,
        redis: RedisSelection,
        database: bool,
    ) -> Result<(), LifespanError> {
        transaction_buffer::check_transaction_buffer(coordination, redis.buffer_presence())?;
        warnings::warn_mock_testing(
            &self.inputs.config.sections.mock_testing_params,
            &GATED_MOCK_PARAM_NAMES,
        );
        self.semantic_filter().await?;
        self.inputs.startup.jwt_auth(cache).await?;
        self.inputs
            .startup
            .run(StartupStep::PromptInjection)
            .await?;
        let max_budget = self.inputs.startup.max_budget();
        if database && max_budget > Decimal::ZERO {
            self.inputs.startup.run(StartupStep::ProxyBudget).await?;
            self.inputs.startup.run(StartupStep::WarmSpend).await?;
        }
        warnings::warn_budget_without_db(max_budget, boot::database_presence(database));
        warnings::warn_fail_closed_without_redis(
            self.inputs
                .config
                .sections
                .rate_limiter_settings
                .fail_closed,
            redis.usage_presence(),
        );
        Ok(())
    }

    async fn semantic_filter(&mut self) -> Result<(), LifespanError> {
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

    async fn service_steps(&mut self, database: bool) -> Result<bool, LifespanError> {
        if database {
            self.inputs.startup.run(StartupStep::BackgroundJobs).await?;
            self.inputs
                .startup
                .run(StartupStep::DefaultTeamBudgets)
                .await?;
            self.inputs.startup.run(StartupStep::UiSettings).await?;
        }
        self.inputs
            .startup
            .run(StartupStep::BackgroundHealthChecks)
            .await?;
        self.inputs
            .startup
            .run(StartupStep::AdaptiveRouterFlusher)
            .await?;
        let model_info = self.inputs.startup.model_info_refresh().await?;
        if database {
            self.inputs
                .startup
                .run(StartupStep::RoiScheduledSync)
                .await?;
        }
        Ok(model_info)
    }

    // manage_tracing: only when general_settings.tracing.store is clickhouse
    async fn tracing(&mut self) -> Result<Option<Box<dyn TracingSession>>, LifespanError> {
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
