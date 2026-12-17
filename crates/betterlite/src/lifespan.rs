pub mod auth_cache;
pub mod config_load;
pub mod config_source;
pub mod error;
pub mod feedback;
pub mod guardrail_boot;
pub mod guardrail_classes;
mod handoff;
pub mod initialize;
pub mod ports;
pub mod production;
pub mod proxy_remainder;
pub mod router_boot;
pub mod shutdown;
pub mod started;
pub mod startup;
pub mod sync_wiring;

#[cfg(test)]
mod handoff_tests;
mod tests;

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use betterlite_auth::master_key_boot::counting::StoredSecretCounter;
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;

use crate::job_scheduler::BoxFuture;

use error::LifespanError;
use ports::ProxyServe;
use ports::ServeAddress;
use ports::ShutdownSteps;
use ports::StartupSteps;

pub trait SemanticFilterStartup: Send + Sync {
    fn run<'filter>(
        &'filter self,
        block: Option<&'filter ConfigValue>,
        router: Option<&'filter Arc<dyn SemanticFilterRuntime>>,
    ) -> BoxFuture<'filter, ()>;
}

#[derive(Debug, thiserror::Error)]
pub enum StartupHookError {
    #[error("worker startup hook failed")]
    Python {
        #[source]
        source: HooksError,
    },
}

pub trait StartupHooks: Send + Sync {
    fn run<'hooks>(
        &'hooks self,
        specs: &'hooks [String],
    ) -> BoxFuture<'hooks, Result<(), StartupHookError>>;
}

pub struct LifespanInputs {
    pub config: Config,
    pub environment: BTreeMap<String, String>,
    pub host: String,
    pub port: u16,
    pub output: Box<dyn Write + Send + Sync>,
    pub stderr: Box<dyn Write + Send + Sync>,
    pub python_hooks: Arc<PythonHooks>,
    pub startup_hooks: Option<Arc<dyn StartupHooks>>,
    pub semantic_filter: Option<Arc<dyn SemanticFilterStartup>>,
    pub semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
    pub stored_secret_counter: Option<Arc<dyn StoredSecretCounter>>,
    pub startup: Arc<dyn StartupSteps>,
    pub shutdown: Arc<dyn ShutdownSteps>,
    pub serve: Arc<dyn ProxyServe>,
}

pub async fn start(inputs: &mut LifespanInputs) -> Result<startup::Startup, LifespanError> {
    startup::start(inputs).await
}

pub async fn stop(
    steps: &dyn ShutdownSteps,
    python_hooks: &PythonHooks,
    started: startup::Started,
) -> Result<(), LifespanError> {
    shutdown::run(
        shutdown::ShutdownInputs {
            steps,
            python_hooks,
        },
        started,
    )
    .await
}

pub async fn run_proxy(mut inputs: LifespanInputs) -> Result<(), LifespanError> {
    let startup::Startup { started, chat } = start(&mut inputs).await?;
    let LifespanInputs {
        config,
        environment,
        host,
        port,
        serve,
        shutdown,
        python_hooks,
        ..
    } = inputs;
    let served = serve
        .run(
            config,
            chat,
            &environment,
            ServeAddress { host: &host, port },
            Arc::clone(&python_hooks),
        )
        .await;
    let stopped = stop(shutdown.as_ref(), python_hooks.as_ref(), started).await;
    match (served, stopped) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(error)) => Err(error),
        (Err(error), Ok(())) => Err(LifespanError::Serve(error)),
        (Err(error), Err(shutdown_error)) => {
            tracing::error!("the proxy shutdown failed after the server stopped: {shutdown_error}");
            Err(LifespanError::Serve(error))
        }
    }
}
