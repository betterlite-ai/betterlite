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

mod handoff_tests;
mod tests;

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, PoisonError, RwLock};

use betterlite_auth::master_key_boot::counting::StoredSecretCounter;
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};
use betterlite_server_ops::hooks::mcp_semantic_filter::SemanticFilterRuntime;
use betterlite_server_ops::hooks::semantic_filter_proxy::SemanticFilterSlot;
use betterlite_server_ops::hooks::semantic_filter_proxy::startup::{
    BlockSources, initialize_from_block,
};

use crate::job_scheduler::BoxFuture;

use error::LifespanError;
use ports::ProxyServe;
use ports::ServeAddress;
use ports::ServeApp;
use ports::ShutdownSteps;
use ports::StartupSteps;
use shutdown::ShutdownInputs;

pub trait SemanticFilterStartup: Send + Sync {
    fn run<'filter>(
        &'filter self,
        block: Option<&'filter ConfigValue>,
        router: Option<&'filter Arc<dyn SemanticFilterRuntime>>,
    ) -> BoxFuture<'filter, ()>;

    // the runner hands over the lifespan's secret lookup and gets the slot run fills for ProxyLogging; a port without one leaves Shared an empty slot
    #[cfg_attr(test, mutants::skip)]
    fn handoff(&self, _secrets: &Arc<SecretLookup>) -> Option<Arc<SemanticFilterSlot>> {
        None
    }
}

// _initialize_semantic_tool_filter over the slot Shared and the database reload hold
pub struct SemanticFilterBoot {
    pub slot: Arc<SemanticFilterSlot>,
    pub environment: BTreeMap<String, String>,
    // the environment alone until the runner hands over the lookup its config built
    pub secrets: RwLock<Arc<SecretLookup>>,
}

impl SemanticFilterStartup for SemanticFilterBoot {
    fn run<'filter>(
        &'filter self,
        block: Option<&'filter ConfigValue>,
        router: Option<&'filter Arc<dyn SemanticFilterRuntime>>,
    ) -> BoxFuture<'filter, ()> {
        Box::pin(async move {
            let secrets = Arc::clone(&self.secrets.read().unwrap_or_else(PoisonError::into_inner));
            let sources = BlockSources {
                secrets,
                environment: self.environment.clone(),
            };
            initialize_from_block(block, &sources, router, &self.slot).await;
        })
    }

    // the lifespan tests run a fake port, and the step itself is tested in betterlite-server-ops
    #[cfg_attr(test, mutants::skip)]
    fn handoff(&self, secrets: &Arc<SecretLookup>) -> Option<Arc<SemanticFilterSlot>> {
        *self.secrets.write().unwrap_or_else(PoisonError::into_inner) = Arc::clone(secrets);
        Some(Arc::clone(&self.slot))
    }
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
    pub loaded_config_path: Option<String>,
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

pub async fn run_proxy(mut inputs: LifespanInputs) -> Result<(), LifespanError> {
    let startup::Startup { started, chat } = startup::start(&mut inputs).await?;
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
    let app = ServeApp {
        config,
        chat,
        startup: started.outputs(),
    };
    let address = ServeAddress { host: &host, port };
    let served = serve.run(app, &environment, address).await;
    let steps = ShutdownInputs {
        steps: shutdown.as_ref(),
        python_hooks: python_hooks.as_ref(),
    };
    let stopped = shutdown::stop(steps, started).await;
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
