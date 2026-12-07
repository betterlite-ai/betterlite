use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_redact::secret::Redactor;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use serde::Serialize;

use super::convert::{CallPayload, RawAnswer, ResponseAnswer};
use super::error::{Failure, native_error};
use super::session::SessionState;
use super::stream::{NativeResponsesStream, live_stream, synthetic_stream};

// A responses create has no place for the files B6040 passes beside the payload.
const UNSUPPORTED_FILES: &str = "the responses call has no place for a file";

// One Python responses session: the environment, the clients and the MCP ports every call of it owns.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeResponsesSession {
    core: Arc<SessionState>,
}

#[pymethods]
impl NativeResponsesSession {
    #[new]
    #[cfg_attr(test, mutants::skip)]
    fn new(settings: &str) -> PyResult<Self> {
        Ok(Self {
            core: Arc::new(SessionState::build(settings)?),
        })
    }

    // responses' sync route: one call on the runtime, blocking this thread with the GIL released
    #[cfg_attr(test, mutants::skip)]
    fn responses(
        &self,
        py: Python<'_>,
        payload: &str,
        blobs: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        if !blobs.is_empty()? {
            return Err(PyValueError::new_err(UNSUPPORTED_FILES));
        }
        let call =
            parse_call(payload).map_err(|failure| native_error(&failure, &self.core.redactor))?;
        let state = Arc::clone(&self.core);
        let created = py
            .detach(move || get_runtime().block_on(super::dispatch::run(&state, &call)))
            .map_err(|failure| native_error(&failure, &self.core.redactor))?;
        answer_tuple(py, created, &self.core.redactor)
    }

    // aresponses' awaitable route, handed back as a coroutine the caller awaits
    #[cfg_attr(test, mutants::skip)]
    fn aresponses<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        blobs: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.awaited_create(py, payload, blobs)
    }

    // aresponses_api_with_mcp runs the same create over the same dispatch
    #[cfg_attr(test, mutants::skip)]
    fn aresponses_api_with_mcp<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        blobs: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.awaited_create(py, payload, blobs)
    }
}

impl NativeResponsesSession {
    fn awaited_create<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        blobs: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if !blobs.is_empty()? {
            return Err(PyValueError::new_err(UNSUPPORTED_FILES));
        }
        let call =
            parse_call(payload).map_err(|failure| native_error(&failure, &self.core.redactor))?;
        future_into_py(py, answer(Arc::clone(&self.core), call))
    }
}

#[cfg_attr(test, mutants::skip)]
async fn answer(state: Arc<SessionState>, call: ResponsesCreateCall) -> PyResult<Py<PyAny>> {
    let created = super::dispatch::run(&state, &call)
        .await
        .map_err(|failure| native_error(&failure, &state.redactor))?;
    Python::attach(|attached| answer_tuple(attached, created, &state.redactor))
}

#[cfg_attr(test, mutants::skip)]
fn parse_call(text: &str) -> Result<ResponsesCreateCall, Failure> {
    let payload = CallPayload::parse(text)?;
    payload.create_call()
}

// The (kind, value) pair Python reads: the response body as JSON text, or the stream it iterates.
#[cfg_attr(test, mutants::skip)]
fn answer_tuple(py: Python<'_>, created: Created<()>, redactor: &Redactor) -> PyResult<Py<PyAny>> {
    match created {
        Created::Responses(stamped) => response_tuple(
            py,
            &ResponseAnswer {
                response: &stamped.response,
                hidden_params: &stamped.hidden,
            },
        ),
        Created::Raw(raw) => response_tuple(
            py,
            &RawAnswer {
                response: &raw,
                hidden_params: BTreeMap::new(),
            },
        ),
        Created::Live(live) => stream_tuple(
            py,
            live_stream(live).map_err(|failure| native_error(&failure, redactor))?,
        ),
        Created::Synthetic(synthetic) => stream_tuple(
            py,
            synthetic_stream(synthetic).map_err(|failure| native_error(&failure, redactor))?,
        ),
        Created::Chat(_) => Err(native_error(&Failure::Answer, redactor)),
    }
}

#[cfg_attr(test, mutants::skip)]
fn response_tuple<T: Serialize>(py: Python<'_>, answer: &T) -> PyResult<Py<PyAny>> {
    let text = serde_json::to_string(answer)
        .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
    Ok(("response", text).into_pyobject(py)?.into_any().unbind())
}

#[cfg_attr(test, mutants::skip)]
fn stream_tuple(py: Python<'_>, stream: NativeResponsesStream) -> PyResult<Py<PyAny>> {
    let handle = Py::new(py, stream)?;
    Ok(("stream", handle).into_pyobject(py)?.into_any().unbind())
}
