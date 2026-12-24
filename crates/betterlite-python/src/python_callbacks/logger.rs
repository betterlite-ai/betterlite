use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::hooks::{ApiCallLogger, PostCallEvent, PreCallEvent};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3_async_runtimes::into_future_with_locals;

use super::entry::Timing;
use super::target::{Outcome, PythonTarget};

// The handlers LiteLLM runs for an async call: pre_call's input_callback, the two async lists and the executor's sync failure_handler
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Handler {
    Input,
    AsyncSuccess,
    AsyncFailure,
    SyncFailure,
}

// One registered Python object behind the registry, with every handler the lists it sits in give it
pub(crate) struct PythonLogger {
    pub(crate) name: String,
    pub(crate) handlers: BTreeSet<Handler>,
    pub(crate) target: Arc<PythonTarget>,
}

impl PythonLogger {
    // the coroutine is built under the GIL, which is released before the caller's loop runs it
    async fn on_loop<F>(&self, start: F) -> PyResult<()>
    where
        F: for<'py> FnOnce(Python<'py>) -> PyResult<Bound<'py, PyAny>> + Send,
    {
        let pending =
            Python::attach(|py| into_future_with_locals(&self.target.shared.locals, start(py)?))?;
        pending.await.map(|_answer| ())
    }

    // LiteLLM submits the sync failure_handler to its executor; here a blocking thread takes the GIL
    async fn sync_failure(&self, event: Arc<LoggerEvent>) -> PyResult<()> {
        let target = Arc::clone(&self.target);
        let ran = self
            .target
            .shared
            .tasks
            .spawn_blocking(move || {
                Python::attach(|py| {
                    target
                        .logged(py, &event, Outcome::Failure(Timing::Sync))
                        .map(|_answer| ())
                })
            })
            .await;
        ran.map_err(|error| PyRuntimeError::new_err(error.to_string()))?
    }
}

#[async_trait]
impl CallbackLogger for PythonLogger {
    fn callback_name(&self) -> &str {
        &self.name
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.on_loop(|py| self.target.logged(py, &event, Outcome::Success(&call)))
            .await
            .map_err(|error| LoggerError::Delivery {
                callback: self.name.clone(),
                message: error.to_string(),
            })
    }

    // the async handler runs first, and a raising one still leaves the sync handler its turn
    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let asynchronous = if self.handlers.contains(&Handler::AsyncFailure) {
            self.on_loop(|py| {
                self.target
                    .logged(py, &event, Outcome::Failure(Timing::Async))
            })
            .await
        } else {
            Ok(())
        };
        let synchronous = if self.handlers.contains(&Handler::SyncFailure) {
            self.sync_failure(event).await
        } else {
            Ok(())
        };
        asynchronous
            .and(synchronous)
            .map_err(|error| LoggerError::Delivery {
                callback: self.name.clone(),
                message: error.to_string(),
            })
    }
}

impl ApiCallLogger for PythonLogger {
    fn log_pre_api_call(&self, event: &PreCallEvent<'_>) -> Result<(), PrePostError> {
        Python::attach(|py| self.target.pre_call(py, event)).map_err(|error| {
            PrePostError::CallbackFailed {
                message: error.to_string(),
            }
        })
    }

    fn log_post_api_call(&self, event: &PostCallEvent<'_>) -> Result<(), PrePostError> {
        Python::attach(|py| self.target.post_call(py, event)).map_err(|error| {
            PrePostError::CallbackFailed {
                message: error.to_string(),
            }
        })
    }
}
