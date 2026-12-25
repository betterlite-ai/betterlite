use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::database_tokens::settings::TokenToggles;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::server::listener::ListenerOptions;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::hooks::semantic_filter_proxy::SemanticFilterSlot;
use betterlite_server_ops::hooks::semantic_filter_proxy::startup::BlockSources;

use super::super::error::RunError;
use super::Launch;
use crate::collector::lifespan::LifespanCollector;
use crate::collector::{CollectorBootstrap, database_env, run_collector, stop_signal};
use crate::lifespan::ports::{ProxyServe, ShutdownSteps, StartupSteps};
use crate::lifespan::{LifespanInputs, SemanticFilterBoot};
use crate::startup_hooks_py::adapter::PyStartupHooks;

const CONFIG_FILE_PATH_VARIABLE: &str = "CONFIG_FILE_PATH";

type LifecycleParts = (
    Arc<dyn StartupSteps>,
    Arc<dyn ShutdownSteps>,
    Arc<dyn ProxyServe>,
);

pub(crate) fn inputs(
    launch: &Launch<'_>,
    config: Config,
    port: u16,
    listener: ListenerOptions,
) -> Result<LifespanInputs, RunError> {
    let (startup, shutdown, serve) = lifecycle_parts(launch)?;
    let python_hooks = Arc::new(PythonHooks::new(hooks_path(launch)));
    // The collector skips the database step that loads the proxy's --config.
    let loaded_config_path = if launch.cli.command.is_none() {
        launch.cli.config.clone()
    } else {
        None
    };
    Ok(LifespanInputs {
        config,
        loaded_config_path,
        environment: launch.environment.clone(),
        host: launch.resolved.server.host.clone(),
        port,
        output: Box::new(launch.ports.io.output.clone()),
        stderr: Box::new(launch.ports.io.stderr.clone()),
        python_hooks: Arc::clone(&python_hooks),
        startup_hooks: Some(Arc::new(PyStartupHooks {
            hooks: python_hooks,
        })),
        semantic_filter: Some(Arc::new(SemanticFilterBoot {
            slot: Arc::new(SemanticFilterSlot::default()),
            sources: RwLock::new(BlockSources {
                secrets: Arc::new(SecretLookup::environment_only()),
                environment: BTreeMap::new(),
            }),
        })),
        // no SemanticFilterRuntime is built yet, so an enabled block logs both of LiteLLM's no-router warnings
        semantic_filter_router: None,
        stored_secret_counter: None,
        startup,
        shutdown,
        serve,
        listener,
    })
}

// startup loads the proxy's config from WORKER_CONFIG or CONFIG_FILE_PATH, so the collector starts from an empty one
pub(crate) async fn collector(
    launch: &mut Launch<'_>,
    address: Option<&str>,
) -> Result<u8, RunError> {
    let failure = |message: String| RunError::Failure { message };
    let handler = launch
        .ports
        .parts
        .collector_handler
        .as_ref()
        .ok_or(RunError::Unavailable {
            feature: "the collector spend event handler",
        })?;
    let bootstrap = CollectorBootstrap::load(launch.environment, address)
        .map_err(|source| failure(source.to_string()))?;
    database_environment(launch, &bootstrap)?;
    let loader = ConfigLoader {
        lookup: launch.environment.clone(),
    };
    let config = loader
        .load("")
        .map_err(|source| failure(source.to_string()))?;
    let mut lifecycle = LifespanCollector {
        // the collector serves no HTTP, so its lifespan keeps uvicorn's listener defaults
        inputs: inputs(
            launch,
            config,
            launch.resolved.server.port,
            ListenerOptions::default(),
        )?,
        started: None,
    };
    let stop = async {
        if let Err(error) = stop_signal().await {
            tracing::error!(%error, "the collector stop signals could not be registered");
        }
    };
    run_collector(&mut lifecycle, Arc::clone(handler), &bootstrap, stop)
        .await
        .map_err(|source| failure(source.to_string()))?;
    Ok(0)
}

// LiteLLM mints the token URL inside apply_to_env; here the serve path's token port writes it first
fn database_environment(
    launch: &mut Launch<'_>,
    bootstrap: &CollectorBootstrap,
) -> Result<(), RunError> {
    let toggles = TokenToggles {
        iam_token_db_auth: bootstrap.database.iam_token_db_auth,
        azure_postgresql_auth: bootstrap.database.azure_postgresql_auth,
    };
    if toggles.iam_token_db_auth || toggles.azure_postgresql_auth {
        let applier = launch
            .ports
            .parts
            .tokens
            .as_deref()
            .ok_or(RunError::Unavailable {
                feature: "database token authentication",
            })?;
        applier.apply(launch.environment, toggles)?;
        // the token port mints only the writer, so a reader that needs its own token would be dropped (B10361)
        let reader_host = bootstrap.database.database_host_read_replica.as_deref();
        if bootstrap.reader_url.is_none() && reader_host.is_some_and(|host| !host.is_empty()) {
            return Err(RunError::Unavailable {
                feature: "database token authentication for the read replica",
            });
        }
    }
    database_env::apply(bootstrap, launch.environment).map_err(|source| RunError::Failure {
        message: source.to_string(),
    })
}

fn hooks_path(launch: &Launch<'_>) -> Option<PathBuf> {
    launch
        .environment
        .get(CONFIG_FILE_PATH_VARIABLE)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| launch.cli.config.as_deref().map(PathBuf::from))
}

fn lifecycle_parts(launch: &Launch<'_>) -> Result<LifecycleParts, RunError> {
    let (Some(startup), Some(shutdown), Some(serve)) = (
        &launch.ports.parts.startup,
        &launch.ports.parts.shutdown,
        &launch.ports.parts.serve,
    ) else {
        return Err(RunError::Unavailable {
            feature: "the proxy startup, shutdown or serve part",
        });
    };
    Ok((Arc::clone(startup), Arc::clone(shutdown), Arc::clone(serve)))
}
