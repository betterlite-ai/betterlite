use std::future::Future;
use std::sync::Arc;

use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::block_in_place;

use super::otel::maybe::push_once;
use super::otel::shared::SharedOtel;
use super::{
    CatalogError, CatalogInputs, CatalogSources, LoggerCatalog, agentops, pointfive, zerobus,
};
use crate::callback_logger::CallbackLogger;
use crate::otel::callbacks::agentops::AgentOpsCallback;
use crate::otel::logger_runtime::LoggerRuntime;

impl CatalogSources {
    // Capture the same live privacy source as the other catalog arms before the catalog closes over it.
    #[must_use]
    pub fn with_pointfive(self, secrets: LiveSecrets) -> LoggerCatalog {
        let privacy = Arc::clone(&self.privacy);
        connect(
            LoggerCatalog::new(self),
            CallbackName::Pointfive,
            secrets,
            move |inputs, runtime, shared, in_memory, live| {
                let sources = CatalogSources {
                    inputs,
                    privacy: Arc::clone(&privacy),
                };
                pointfive::build(sources, runtime, shared, in_memory, live)
            },
        )
    }
}

// the workspace denies clippy::multiple_inherent_impl and catalog.rs holds LoggerCatalog's one inherent impl, so the builders live on a trait
pub trait ConnectedArms {
    #[must_use]
    fn with_agentops(self, callback: AgentOpsCallback) -> Self;

    // the server's one LiveSecrets, so every zerobus flush reads the manager and the live map
    #[must_use]
    fn with_zerobus(self, secrets: LiveSecrets) -> Self;
}

impl ConnectedArms for LoggerCatalog {
    fn with_agentops(self, callback: AgentOpsCallback) -> Self {
        connect(self, CallbackName::Agentops, callback, agentops::build)
    }

    fn with_zerobus(self, secrets: LiveSecrets) -> Self {
        connect(self, CallbackName::Zerobus, secrets, zerobus::build)
    }
}

// a with_* builder hands its startup value to the arm through the catalog's own build closure
fn connect<S, Arm>(
    mut catalog: LoggerCatalog,
    callback: CallbackName,
    startup: S,
    arm: Arm,
) -> LoggerCatalog
where
    S: Send + Sync + 'static,
    Arm: Fn(
            &CatalogInputs,
            Option<&LoggerRuntime>,
            &SharedOtel,
            &mut Vec<Arc<dyn CallbackLogger>>,
            Option<&S>,
        ) -> Result<Arc<dyn CallbackLogger>, CatalogError>
        + Send
        + Sync
        + 'static,
{
    let dispatch = Arc::clone(&catalog.build);
    catalog.build = Arc::new(
        move |name: CallbackName,
              inputs: &CatalogInputs,
              runtime: Option<&LoggerRuntime>,
              shared: &SharedOtel,
              in_memory: &mut Vec<Arc<dyn CallbackLogger>>|
              -> Result<Arc<dyn CallbackLogger>, CatalogError> {
            if name == callback {
                let logger = arm(inputs, runtime, shared, in_memory, Some(&startup))?;
                push_once(in_memory, &logger);
                return Ok(logger);
            }
            dispatch(name, inputs, runtime, shared, in_memory)
        },
    );
    catalog
}

// an arm's __init__ read runs while the catalog builds synchronously, and block_in_place panics on a current-thread runtime
pub(crate) fn block_on_init<Read>(read: Read) -> Result<Read::Output, CatalogError>
where
    Read: Future,
{
    let handle = Handle::try_current()
        .ok()
        .filter(|current| current.runtime_flavor() == RuntimeFlavor::MultiThread)
        .ok_or_else(|| CatalogError::Init {
            message: "this logger reads its settings at init by blocking a worker of a multi-thread tokio runtime, and this code runs outside one".to_owned(),
        })?;
    Ok(block_in_place(|| handle.block_on(read)))
}
