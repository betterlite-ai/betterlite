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
use betterlite_server::server::listener::ListenerOptions;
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

    // the runner hands over the lifespan's lookup and environment for the slot run fills; a port without one leaves Shared an empty slot, as lifespan::tests::a_port_without_a_slot_leaves_proxy_logging_without_one checks outside B138's mutants filter
    #[cfg_attr(test, mutants::skip)]
    fn handoff(&self, _sources: BlockSources) -> Option<Arc<SemanticFilterSlot>> {
        None
    }
}

// _initialize_semantic_tool_filter over the slot Shared and the database reload hold
pub struct SemanticFilterBoot {
    pub slot: Arc<SemanticFilterSlot>,
    // the runner's handoff replaces these with the lifespan's lookup and environment before the step runs
    pub sources: RwLock<BlockSources>,
}

impl SemanticFilterStartup for SemanticFilterBoot {
    fn run<'filter>(
        &'filter self,
        block: Option<&'filter ConfigValue>,
        router: Option<&'filter Arc<dyn SemanticFilterRuntime>>,
    ) -> BoxFuture<'filter, ()> {
        Box::pin(async move {
            let sources = self
                .sources
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            initialize_from_block(block, &sources, router, &self.slot).await;
        })
    }

    // B138's mutants filter runs only betterlite-server-ops tests; lifespan::tests::the_boot_port_hands_its_slot_to_proxy_logging_and_reads_the_environment covers this
    #[cfg_attr(test, mutants::skip)]
    fn handoff(&self, sources: BlockSources) -> Option<Arc<SemanticFilterSlot>> {
        *self.sources.write().unwrap_or_else(PoisonError::into_inner) = sources;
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

// The collector shares startup and shutdown with the proxy but never opens an HTTP listener.
pub struct ProxyLifespanInputs {
    pub lifecycle: LifespanInputs,
    pub listener: ListenerOptions,
}

pub async fn run_proxy(request: ProxyLifespanInputs) -> Result<(), LifespanError> {
    let mut inputs = request.lifecycle;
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
        listener: request.listener,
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
