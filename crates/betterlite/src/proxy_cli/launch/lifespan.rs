use std::path::PathBuf;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_server_management::python_hooks::PythonHooks;

use super::super::error::RunError;
use super::Launch;
use crate::lifespan::LifespanInputs;
use crate::lifespan::ports::{ProxyServe, ShutdownSteps, StartupSteps};
use crate::startup_hooks_py::adapter::PyStartupHooks;

const CONFIG_FILE_PATH_VARIABLE: &str = "CONFIG_FILE_PATH";

type LifecycleParts = (
    Arc<dyn StartupSteps>,
    Arc<dyn ShutdownSteps>,
    Arc<dyn ProxyServe>,
);

pub(super) fn inputs(
    launch: &Launch<'_>,
    config: Config,
    port: u16,
) -> Result<LifespanInputs, RunError> {
    let (startup, shutdown, serve) = lifecycle_parts(launch)?;
    let python_hooks = Arc::new(PythonHooks::new(hooks_path(launch)));
    Ok(LifespanInputs {
        config,
        environment: launch.environment.clone(),
        host: launch.resolved.server.host.clone(),
        port,
        output: Box::new(launch.ports.io.output.clone()),
        stderr: Box::new(launch.ports.io.stderr.clone()),
        python_hooks: Arc::clone(&python_hooks),
        startup_hooks: Some(Arc::new(PyStartupHooks {
            hooks: python_hooks,
        })),
        semantic_filter: None,
        semantic_filter_router: None,
        stored_secret_counter: None,
        startup,
        shutdown,
        serve,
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
