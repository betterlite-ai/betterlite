use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::messages_native_call::records::CallSettings;
use pyo3::types::PyAnyMethods as _;
use pyo3::{PyErr, Python};
use serde::Deserialize;
use tokio::sync::{Semaphore, TryAcquireError};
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
    #[error("no Python interpreter available for router_settings")]
    NoInterpreter,
    #[error("Python could not return router_settings: {diagnostic}")]
    Python {
        diagnostic: String,
        #[source]
        source: PyErr,
    },
    #[error("router_settings is overloaded: {0}")]
    Busy(#[from] TryAcquireError),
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
    pub(super) tasks: TaskTracker,
    pub(super) slots: Arc<Semaphore>,
}

impl Default for PackageSettings {
    fn default() -> Self {
        Self {
            tasks: TaskTracker::new(),
            slots: Arc::new(Semaphore::new(16)),
        }
    }
}

impl PackageSettings {
    pub(super) async fn run<F>(&self, job: F) -> Result<String, SettingsError>
    where
        F: FnOnce() -> Result<String, SettingsError> + Send + 'static,
    {
        let permit = Arc::clone(&self.slots).try_acquire_owned()?;
        self.tasks
            .spawn_blocking(move || {
                // Cancellation drops the caller's join handle while Python may still be busy.
                let _slot = permit;
                job()
            })
            .await?
    }
}

#[async_trait]
impl SettingsSource for PackageSettings {
    async fn read(&self) -> Result<String, SettingsError> {
        self.run(|| {
            Python::try_attach(|py| {
                py.import("betterlite._messages.calls")
                    .and_then(|module| module.call_method0("router_settings"))
                    .and_then(|value| value.extract::<String>())
                    .map_err(|source| SettingsError::Python {
                        diagnostic: source.value(py).to_string(),
                        source,
                    })
            })
            .ok_or(SettingsError::NoInterpreter)?
        })
        .await
    }
}
