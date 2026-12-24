use std::sync::Arc;

use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::otel::maybe::push_once;
use super::otel::shared::SharedOtel;
use super::pointfive::PointFiveStartup;
use super::{ArmBuild, CatalogError, CatalogInputs, LoggerCatalog, agentops, pointfive, zerobus};
use crate::callback_logger::CallbackLogger;
use crate::otel::callbacks::agentops::AgentOpsCallback;
use crate::otel::logger_runtime::LoggerRuntime;

// the build every connected arm shares: the dispatch inputs and the value its startup step resolved
#[rustfmt::skip]
pub(super) type ConnectedArm<S> = fn(&CatalogInputs, Option<&LoggerRuntime>, &SharedOtel, &mut Vec<Arc<dyn CallbackLogger>>, Option<&S>) -> Result<Arc<dyn CallbackLogger>, CatalogError>;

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
    fn with_agentops(mut self, callback: AgentOpsCallback) -> Self {
        self.build = wrap(
            Arc::clone(&self.build),
            CallbackName::Agentops,
            callback,
            agentops::build,
        );
        self
    }

    fn with_pointfive(mut self, startup: PointFiveStartup) -> Self {
        self.build = wrap(
            Arc::clone(&self.build),
            CallbackName::Pointfive,
            startup,
            pointfive::build,
        );
        self
    }

    fn with_zerobus(mut self, secrets: LiveSecrets) -> Self {
        self.build = wrap(
            Arc::clone(&self.build),
            CallbackName::Zerobus,
            secrets,
            zerobus::build,
        );
        self
    }
}

// a with_* builder hands its startup value to the arm through the catalog's own build closure
pub(super) fn wrap<S: Send + Sync + 'static>(
    dispatch: ArmBuild,
    callback: CallbackName,
    startup: S,
    arm: ConnectedArm<S>,
) -> ArmBuild {
    Arc::new(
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
    )
}
