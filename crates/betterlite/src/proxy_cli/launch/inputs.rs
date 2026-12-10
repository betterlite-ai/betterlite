use std::path::PathBuf;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_server_management::python_hooks::PythonHooks;

use super::CONFIG_FILE_PATH_VARIABLE;
use super::Launch;
use crate::lifespan::LifespanInputs;
use crate::lifespan::ports::{ProxyServe, ShutdownSteps, StartupSteps};
use crate::proxy_cli::error::RunError;
use crate::startup_hooks_py::adapter::PyStartupHooks;

type LifecycleParts = (
    Arc<dyn StartupSteps>,
    Arc<dyn ShutdownSteps>,
    Arc<dyn ProxyServe>,
);

impl Launch<'_> {
    fn hooks_path(&self) -> Option<PathBuf> {
        self.environment
            .get(CONFIG_FILE_PATH_VARIABLE)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.cli.config.as_deref().map(PathBuf::from))
    }

    fn lifecycle_parts(&self) -> Result<LifecycleParts, RunError> {
        let (Some(startup), Some(shutdown), Some(serve)) = (
            &self.ports.parts.startup,
            &self.ports.parts.shutdown,
            &self.ports.parts.serve,
        ) else {
            return Err(RunError::Unavailable {
                feature: "the proxy startup, shutdown or serve part",
            });
        };
        Ok((Arc::clone(startup), Arc::clone(shutdown), Arc::clone(serve)))
    }

    pub(super) fn inputs(&self, config: Config, port: u16) -> Result<LifespanInputs, RunError> {
        let (startup, shutdown, serve) = self.lifecycle_parts()?;
        let python_hooks = Arc::new(PythonHooks::new(self.hooks_path()));
        Ok(LifespanInputs {
            config,
            environment: self.environment.clone(),
            host: self.resolved.server.host.clone(),
            port,
            output: Box::new(self.ports.io.output.clone()),
            stderr: Box::new(self.ports.io.stderr.clone()),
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
}
