use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;

use betterlite_logging::metrics_cleanup::{CleanupError, mark_dead_workers};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_prometheus::multiprocess::writer::MultiProcessWriter;

use crate::lifespan::LifespanInputs;
use crate::lifespan::config_source::{self, ConfigSource};
use crate::lifespan::error::LifespanError;
use crate::lifespan::initialize;
use crate::lifespan::ports::TracingSession;
use crate::lifespan::started::Started;
use crate::verbose_levels::plan_verbose_levels;

pub mod boot;
mod database;
pub mod filter;
mod first;
mod handoff;
mod limiter;
mod loading;
pub mod migrations;
pub mod redis;
mod runner;
mod shared;

const PROMETHEUS_DIR: &str = "PROMETHEUS_MULTIPROC_DIR";
const STARTUP_HOOKS: &str = "LITELLM_WORKER_STARTUP_HOOKS";
const DATABASE_URL: &str = "DATABASE_URL";
const LITELLM_LOG: &str = "LITELLM_LOG";

pub struct Startup {
    pub started: Started,
    pub chat: ChatExecutor,
}

pub async fn start(inputs: &mut LifespanInputs) -> Result<Startup, LifespanError> {
    let first = first::made_first()?;
    let (tasks, health_cancel) = (first.tasks.clone(), first.health_cancel.clone());
    inputs
        .startup
        .configure_runtime(tasks.clone(), health_cancel.clone());
    let mut runner = Runner { inputs };
    let mut booting = runner::Booting {
        runner: &mut runner,
        opened: None,
    };
    // boot's state is about 16 KB, so it lives on the heap instead of in every caller's future
    match Box::pin(booting.boot(&first)).await {
        Ok(startup) => Ok(startup),
        Err(error) => {
            database::stop_tracked(&tasks, &health_cancel).await;
            if let Some(opened) = booting.opened.take() {
                database::close_opened(opened).await;
            }
            Err(error)
        }
    }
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

fn prometheus_registry(directory: Option<&Path>) -> Arc<CollectorRegistry> {
    let Some(folder) = directory else {
        return Arc::new(CollectorRegistry::default());
    };
    match MultiProcessWriter::new(folder.to_path_buf(), process::id()) {
        Ok(writer) => Arc::new(CollectorRegistry::multiprocess(writer)),
        // LiteLLM keeps starting and drops the in-flight gauge it cannot build in that folder
        Err(error) => {
            tracing::warn!("Prometheus metrics stay in this process: {error}");
            Arc::new(CollectorRegistry::default())
        }
    }
}
