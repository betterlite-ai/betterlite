use std::sync::Arc;

use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::otel::maybe::push_once;
use super::otel::shared::SharedOtel;
use super::pointfive::PointFiveStartup;
use super::{CatalogError, CatalogInputs, LoggerCatalog, agentops, pointfive, zerobus};
use crate::callback_logger::CallbackLogger;
use crate::otel::callbacks::agentops::AgentOpsCallback;
use crate::otel::logger_runtime::LoggerRuntime;

// the build every connected arm shares: the dispatch inputs and the value its startup step resolved
type ConnectedArm<S> = fn(
    &CatalogInputs,
    Option<&LoggerRuntime>,
    &SharedOtel,
    &mut Vec<Arc<dyn CallbackLogger>>,
    Option<&S>,
) -> Result<Arc<dyn CallbackLogger>, CatalogError>;

// the workspace denies clippy::multiple_inherent_impl and catalog.rs holds LoggerCatalog's one inherent impl, so the builders live on a trait
pub trait ConnectedArms {
    #[must_use]
    fn with_agentops(self, callback: AgentOpsCallback) -> Self;

    #[must_use]
    fn with_pointfive(self, startup: PointFiveStartup) -> Self;

    // the server's one LiveSecrets, so every zerobus flush reads the manager and the live map
    #[must_use]
    fn with_zerobus(self, secrets: LiveSecrets) -> Self;
}

impl ConnectedArms for LoggerCatalog {
    fn with_agentops(self, callback: AgentOpsCallback) -> Self {
        connect(self, CallbackName::Agentops, callback, agentops::build)
    }

    fn with_pointfive(self, startup: PointFiveStartup) -> Self {
        connect(self, CallbackName::Pointfive, startup, pointfive::build)
    }

    fn with_zerobus(self, secrets: LiveSecrets) -> Self {
        connect(self, CallbackName::Zerobus, secrets, zerobus::build)
    }
}

// a with_* builder hands its startup value to the arm through the catalog's own build closure
fn connect<S>(
    mut catalog: LoggerCatalog,
    callback: CallbackName,
    startup: S,
    arm: ConnectedArm<S>,
) -> LoggerCatalog
where
    S: Send + Sync + 'static,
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
