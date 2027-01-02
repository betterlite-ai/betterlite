use async_trait::async_trait;
use betterlite_core::api::messages_native_call::records::CallSettings;
use pyo3::types::PyAnyMethods as _;
use pyo3::{PyErr, Python};
use serde::Deserialize;
use tokio::task::JoinError;
use tokio_util::task::TaskTracker;

use crate::messages::convert::PromptCaching;
use crate::messages::error::SessionError;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SettingsWire {
    pub(super) settings: CallSettings,
    pub(super) prompt_caching: PromptCaching,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SettingsError {
    // Formatting a PyErr would reattach to Python on the runtime worker.
    #[error("Python could not return router_settings")]
    Python(#[from] PyErr),
    #[error("the router_settings task failed: {0}")]
    Join(#[from] JoinError),
    #[error("invalid router_settings: {0}")]
    Parse(#[from] serde_path_to_error::Error<serde_json::Error>),
    #[error("invalid data after router_settings: {0}")]
    Trailing(#[from] serde_json::Error),
    #[error("invalid prompt caching in router_settings: {0}")]
    Caching(#[from] SessionError),
}

#[async_trait]
pub(crate) trait SettingsSource: Send + Sync {
    async fn read(&self) -> Result<String, SettingsError>;
}

pub(crate) struct PackageSettings {
    pub(crate) tasks: TaskTracker,
}

#[async_trait]
impl SettingsSource for PackageSettings {
    async fn read(&self) -> Result<String, SettingsError> {
        self.tasks
            .spawn_blocking(|| {
                Python::attach(|py| {
                    py.import("betterlite._messages.calls")?
                        .call_method0("router_settings")?
                        .extract::<String>()
                })
            })
            .await?
            .map_err(SettingsError::from)
    }
}
