use std::sync::Arc;

use betterlite_config::sections::callback_settings::names::CallbackName;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::otel::maybe;
use super::otel::shared::SharedOtel;
use super::pointfive::PointFiveStartup;
use super::{ArmBuild, CatalogError, CatalogInputs, LoggerCatalog, agentops, pointfive, zerobus};
use crate::callback_logger::CallbackLogger;
use crate::otel::callbacks::agentops::AgentOpsCallback;
use crate::otel::logger_runtime::LoggerRuntime;

// a connected arm's build: the catalog's own inputs and the startup value its with_ builder handed over
pub(super) type ConnectedArm<S> = fn(
    &CatalogInputs,
    Option<&LoggerRuntime>,
    &SharedOtel,
    &mut Vec<Arc<dyn CallbackLogger>>,
    Option<&S>,
) -> Result<Arc<dyn CallbackLogger>, CatalogError>;

// a with_ builder hands its startup value to the arm through the catalog's own build closure
#[must_use]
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
                maybe::push_once(in_memory, &logger);
                return Ok(logger);
            }
            dispatch(name, inputs, runtime, shared, in_memory)
        },
    )
}

impl LoggerCatalog {
    #[must_use]
    pub fn with_agentops(mut self, callback: AgentOpsCallback) -> Self {
        let dispatch = Arc::clone(&self.build);
        self.build = wrap(dispatch, CallbackName::Agentops, callback, agentops::build);
        self
    }

    #[must_use]
    pub fn with_pointfive(mut self, startup: PointFiveStartup) -> Self {
        let dispatch = Arc::clone(&self.build);
        self.build = wrap(dispatch, CallbackName::Pointfive, startup, pointfive::build);
        self
    }

    // zerobus reads its connection through the server's one live reader, so a manager or a UI write reaches the next flush
    #[must_use]
    pub fn with_zerobus(mut self, secrets: LiveSecrets) -> Self {
        let dispatch = Arc::clone(&self.build);
        self.build = wrap(dispatch, CallbackName::Zerobus, secrets, zerobus::build);
        self
    }
}
