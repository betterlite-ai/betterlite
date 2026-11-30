use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::messages_native_execute::entry::MessagesExecuteStream;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_http::error::HttpError;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use tokio::sync::Mutex;

use super::convert::MessagesFailure;
use super::error::native_error;

// The provider's server-sent event bytes as B1134 hands them to the Python stream.
pub(super) struct SseStream {
    pub(super) inner: BoxStream<'static, Result<Vec<u8>, HttpError>>,
}

#[async_trait]
impl MessagesExecuteStream for SseStream {
    #[cfg_attr(test, mutants::skip)]
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        match self.inner.next().await {
            None => Ok(None),
            Some(Ok(bytes)) => Ok(Some(bytes)),
            // a body read that fails mid-stream surfaces as the 500 LiteLLM's httpx read raises
            Some(Err(error)) => Err(MessagesExecuteError::Raised(Box::new(RaisedException {
                class: "InternalServerError".to_owned(),
                message: error.to_string(),
                status: Some(500_u16),
                kind: None,
                param: None,
                code: None,
            }))),
        }
    }
}

// One Anthropic stream, handed out as the raw bytes Python iterates.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeMessagesStream {
    stream: Arc<Mutex<Option<Box<dyn MessagesExecuteStream>>>>,
}

impl From<Box<dyn MessagesExecuteStream>> for NativeMessagesStream {
    #[cfg_attr(test, mutants::skip)]
    fn from(stream: Box<dyn MessagesExecuteStream>) -> Self {
        Self {
            stream: Arc::new(Mutex::new(Some(stream))),
        }
    }
}

#[pymethods]
impl NativeMessagesStream {
    // the blocking form the sync handler returns, waiting on the lock with the GIL released
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn next_chunk(&self, py: Python<'_>) -> PyResult<Option<Py<PyBytes>>> {
        let stream = Arc::clone(&self.stream);
        let answer = py.detach(move || get_runtime().block_on(async move { next(&stream).await }));
        let chunk = answer.map_err(|failure| native_error(&failure))?;
        Ok(chunk.map(|bytes| PyBytes::new(py, &bytes).unbind()))
    }

    // the awaitable form the async function returns, needing a Python event loop a Rust test has none of
    #[cfg_attr(test, mutants::skip)]
    fn anext_chunk<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = Arc::clone(&self.stream);
        future_into_py(py, async move {
            let chunk = next(&stream)
                .await
                .map_err(|failure| native_error(&failure))?;
            Python::attach(
                |attached| Ok(chunk.map(|bytes| PyBytes::new(attached, &bytes).unbind())),
            )
        })
    }

    // close after the end does nothing and does not raise
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn close(&self, py: Python<'_>) {
        let stream = Arc::clone(&self.stream);
        let closing = async move { *stream.lock().await = None };
        py.detach(move || get_runtime().block_on(closing));
    }

    #[cfg_attr(test, mutants::skip)]
    fn aclose<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = Arc::clone(&self.stream);
        future_into_py(py, async move {
            *stream.lock().await = None;
            Ok::<(), PyErr>(())
        })
    }
}

#[cfg_attr(test, mutants::skip)]
async fn next(
    stream: &Arc<Mutex<Option<Box<dyn MessagesExecuteStream>>>>,
) -> Result<Option<Vec<u8>>, MessagesFailure> {
    let mut guard = stream.lock().await;
    match guard.as_mut() {
        Some(inner) => inner
            .next_chunk()
            .await
            .map_err(|error| stream_failure(&error)),
        None => Ok(None),
    }
}

#[cfg_attr(test, mutants::skip)]
fn stream_failure(error: &MessagesExecuteError) -> MessagesFailure {
    match error {
        MessagesExecuteError::Raised(raised) => MessagesFailure {
            class: raised.class.clone(),
            message: raised.message.clone(),
            status: raised.status,
            model: None,
            provider: None,
        },
        MessagesExecuteError::Transform(_)
        | MessagesExecuteError::FakeStream(_)
        | MessagesExecuteError::MissingAttribute { .. }
        | MessagesExecuteError::DuplicateKeyword { .. }
        | MessagesExecuteError::AdvisorNotBuilt
        | MessagesExecuteError::FieldType { .. }
        | MessagesExecuteError::Classified(_) => MessagesFailure::plain(error.to_string()),
    }
}
