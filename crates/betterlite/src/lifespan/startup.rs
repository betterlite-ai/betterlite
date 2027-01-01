use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;

use betterlite_logging::metrics_cleanup::{CleanupError, mark_dead_workers};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_prometheus::multiprocess::writer::MultiProcessWriter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::shared_ports::secrets::production_secret_lookup;
use betterlite_server::state::shared::SharedCli;

use self::shared::Shared;
use crate::lifespan::LifespanInputs;
use crate::lifespan::config_source::{self, ConfigSource};
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::initialize;
use crate::lifespan::ports::TraceStart;
use crate::lifespan::started::Started;
use crate::verbose_levels::plan_verbose_levels;

pub mod boot;
mod database;
pub mod filter;
mod first;
mod guardrails;
mod handoff;
mod jobs;
mod limiter;
mod loading;
pub mod migrations;
pub mod model_sync;
mod non_llm;
pub mod redis;
mod runner;
mod scheduler;
mod shared;
mod spend;
mod sync;

const PROMETHEUS_DIR: &str = "PROMETHEUS_MULTIPROC_DIR";
const STARTUP_HOOKS: &str = "LITELLM_WORKER_STARTUP_HOOKS";
const DATABASE_URL: &str = "DATABASE_URL";
const LITELLM_LOG: &str = "LITELLM_LOG";

pub struct Startup {
    pub started: Started,
    pub chat: ChatExecutor,
}

pub async fn start(inputs: &mut LifespanInputs) -> Result<Startup, LifespanError> {
    start_with_secrets(
        inputs,
        Arc::new(production_secret_lookup(&inputs.environment)),
    )
    .await
}

pub(super) async fn start_with_secrets(
    inputs: &mut LifespanInputs,
    secrets: Arc<SecretLookup>,
) -> Result<Startup, LifespanError> {
    let first = first::made_first(inputs.startup.spend_runtime())?;
    let (tasks, health_cancel) = (first.tasks.clone(), first.health_cancel.clone());
    inputs
        .startup
        .configure_runtime(tasks.clone(), health_cancel.clone());
    let mut runner = Runner { inputs, secrets };
    let mut booting = runner::Booting {
        runner: &mut runner,
        opened: None,
        registration: scheduler::Registration::default(),
    };
    // boot's state is about 16 KB, so it lives on the heap instead of in every caller's future
    match Box::pin(booting.boot(&first)).await {
        Ok(startup) => Ok(startup),
        Err(error) => {
            booting
                .registration
                .rollback(
                    booting.runner.inputs.shutdown.as_ref(),
                    &first.spend_runtime,
                )
                .await;
            database::stop_tracked(&tasks, &health_cancel).await;
            if let Some(opened) = booting.opened.take() {
                database::close_opened(opened).await;
            }
            Err(error)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigFileError {
    #[error("{path} could not be loaded, and the config loader logged the cause")]
    Rejected { path: String },
}

struct Runner<'inputs> {
    inputs: &'inputs mut LifespanInputs,
    secrets: Arc<SecretLookup>,
}

impl LifespanInputs {
    pub(super) async fn load_config_file(
        &mut self,
        path: &str,
        secrets: &SecretLookup,
    ) -> Result<(), LifespanError> {
        // WORKER_CONFIG can point back to the file the CLI already loaded and applied overrides to.
        if self.loaded_config_path.take().as_deref() != Some(path) {
            match config_source::load(path, &self.environment, secrets, &self.python_hooks).await {
                Ok(loaded) => self.config = loaded,
                Err(LifespanError::ConfigFile { .. }) => {
                    let rejected = ConfigFileError::Rejected {
                        path: path.to_owned(),
                    };
                    return Err(LifespanError::Step(StepError::new("config_file", rejected)));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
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
    async fn configuration(&mut self) -> Result<(Option<String>, SharedCli, bool), LifespanError> {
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
                self.inputs.load_config_file(&path, &self.secrets).await?;
                Ok((Some(path), SharedCli::default(), false))
            }
            ConfigSource::Bucket => Err(LifespanError::NotBuilt {
                feature: "LITELLM_CONFIG_BUCKET_NAME",
            }),
            ConfigSource::WorkerObject(values) => {
                let (path, model) = initialize::run(self.inputs, &values, &self.secrets).await?;
                Ok((path, model.cli, model.general.add_function_to_prompt))
            }
            ConfigSource::None => Ok((None, SharedCli::default(), false)),
        }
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
    async fn tracing(&self, shared: &Shared) -> Result<Option<TraceStart>, LifespanError> {
        if !self.inputs.config.sections.agent_tracing.enabled {
            return Ok(None);
        }
        let startup = &self.inputs.startup;
        Ok(startup
            .start_tracing(&self.inputs.config, &shared.callbacks)
            .await?)
    }
}

fn prometheus_directory(environment: &BTreeMap<String, String>) -> Option<PathBuf> {
    environment
        .get(PROMETHEUS_DIR)
        .filter(|directory| !directory.is_empty())
        .map(PathBuf::from)
}

fn prometheus_registry(directory: Option<&Path>) -> Result<Arc<CollectorRegistry>, LifespanError> {
    let Some(folder) = directory else {
        return Ok(Arc::new(CollectorRegistry::default()));
    };
    let writer = MultiProcessWriter::new(folder.to_path_buf(), process::id())
        .map_err(|source| LifespanError::Multiprocess { source })?;
    Ok(Arc::new(CollectorRegistry::multiprocess(writer)))
}
