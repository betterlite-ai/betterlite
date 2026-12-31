use std::sync::Arc;

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};

use super::convert::MessagesAnswer;
use super::error::native_error;
use super::session::MessagesCore;
use super::stream::NativeMessagesStream;
use crate::user_secret_manager::session_lookup;

// B6040 sends a file as bytes beside the payload, and an Anthropic messages body has no part for one.
const UNSUPPORTED_FILES: &str = "the anthropic messages call has no place for a file";

// One Python messages session: the client, catalogs and credentials every call of this instance owns.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeMessagesSession {
    core: Arc<MessagesCore>,
}

#[pymethods]
impl NativeMessagesSession {
    #[new]
    #[cfg_attr(test, mutants::skip)]
    fn new(settings: &str) -> PyResult<Self> {
        let mut core = MessagesCore::build(settings)?;
        core.secrets.lookup = Arc::new(session_lookup());
        Ok(Self {
            core: Arc::new(core),
        })
    }

    // anthropic_messages_handler's sync route: one call on the runtime, blocking this thread with the GIL released
    #[cfg_attr(test, mutants::skip)]
    fn messages(
        &self,
        py: Python<'_>,
        payload: &str,
        blobs: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        if !blobs.is_empty()? {
            return Err(PyValueError::new_err(UNSUPPORTED_FILES));
        }
        let answer = py
            .detach(|| get_runtime().block_on(self.core.messages(payload)))
            .map_err(|failure| native_error(&failure))?;
        answer_tuple(py, answer)
    }

    // anthropic_messages' awaitable route, handed back as a coroutine the caller awaits
    #[cfg_attr(test, mutants::skip)]
    fn amessages<'py>(
        &self,
        py: Python<'py>,
        payload: String,
        blobs: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if !blobs.is_empty()? {
            return Err(PyValueError::new_err(UNSUPPORTED_FILES));
        }
        let core = Arc::clone(&self.core);
        future_into_py(py, async move {
            let answer = core
                .messages(&payload)
                .await
                .map_err(|failure| native_error(&failure))?;
            Python::attach(|attached| answer_tuple(attached, answer))
        })
    }
}

// The (kind, value) pair Python reads: the response body as JSON text, or the stream it iterates.
#[cfg_attr(test, mutants::skip)]
fn answer_tuple(py: Python<'_>, answer: MessagesAnswer) -> PyResult<Py<PyAny>> {
    match answer {
        MessagesAnswer::Response(body) => {
            let text = serde_json::to_string(&body)
                .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
            Ok(("response", text).into_pyobject(py)?.into_any().unbind())
        }
        MessagesAnswer::Stream(stream) => {
            let handle = Py::new(py, NativeMessagesStream::from(stream))?;
            Ok(("stream", handle).into_pyobject(py)?.into_any().unbind())
        }
    }
}
