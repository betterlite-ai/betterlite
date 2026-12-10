pub mod auth_cache;
pub mod config_source;
pub mod error;
pub mod feedback;
pub mod initialize;
pub mod ports;
pub mod proxy_remainder;
pub mod shutdown;
pub mod startup;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use betterlite_auth::master_key_boot::counting::StoredSecretCounter;
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;

use error::LifespanError;
use ports::ProxyServe;
use ports::ShutdownSteps;
use ports::StartupSteps;
use startup::Started;

pub trait SemanticFilterStartup: Send + Sync {
    fn run<'a>(
        &'a self,
        block: Option<&'a ConfigValue>,
        router: Option<&'a Arc<dyn SemanticFilterRuntime>>,
    ) -> crate::job_scheduler::BoxFuture<'a, ()>;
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
    fn run<'a>(
        &'a self,
        specs: &'a [String],
    ) -> crate::job_scheduler::BoxFuture<'a, Result<(), StartupHookError>>;
}

pub struct LifespanInputs {
    pub config: Config,
    pub environment: BTreeMap<String, String>,
    pub cli: config_source::CliValues,
    pub host: String,
    pub port: u16,
    pub output: Box<dyn Write + Send>,
    pub python_hooks: Arc<PythonHooks>,
    pub startup_hooks: Option<Arc<dyn StartupHooks>>,
    pub semantic_filter: Option<Arc<dyn SemanticFilterStartup>>,
    pub semantic_filter_router: Option<Arc<dyn SemanticFilterRuntime>>,
    pub stored_secret_counter: Option<Arc<dyn StoredSecretCounter>>,
    pub startup: Arc<dyn StartupSteps>,
    pub shutdown: Arc<dyn ShutdownSteps>,
    pub serve: Arc<dyn ProxyServe>,
}

pub async fn run_proxy(inputs: LifespanInputs) -> Result<(), LifespanError> {
    let mut inputs = inputs;
    let started = startup::run(&mut inputs).await?;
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
    let served = serve.run(config, &environment, &host, port).await;
    let stopped = shutdown::run(
        shutdown::ShutdownInputs {
            steps: shutdown.as_ref(),
            python_hooks: python_hooks.as_ref(),
        },
        started,
    )
    .await;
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
