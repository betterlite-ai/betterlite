use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::PyList;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use serde::Serialize;

use super::convert::{CallPayload, RawAnswer, ResponseAnswer};
use super::error::{Failure, native_error};
use super::session::SessionState;
use super::stream::{live_stream, synthetic_stream};
use super::tool_calls::NativeToolCalls;

// One Python responses session: the environment, the clients and the MCP ports every call of it owns.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeResponsesSession {
    core: Arc<SessionState>,
}

#[pymethods]
impl NativeResponsesSession {
    // building a session parses the catalog and the clients, so the calling thread's GIL is released
    #[new]
    #[cfg_attr(test, mutants::skip)]
    fn new(
        py: Python<'_>,
        settings: &str,
        tool_calls: PyRef<'_, NativeToolCalls>,
    ) -> PyResult<Self> {
        let owned_settings = settings.to_owned();
        let cache = Arc::clone(&tool_calls.cache);
        drop(tool_calls);
        let core = py.detach(move || SessionState::build(&owned_settings, cache))?;
        Ok(Self {
            core: Arc::new(core),
        })
    }

    // responses' sync route: one call on the runtime, blocking this thread with the GIL released
    #[cfg_attr(test, mutants::skip)]
    fn responses(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Py<PyAny>> {
        let call = CallPayload::read(payload)
            .map_err(|error| native_error(&Failure::Convert(error), &self.core.redactor))?;
        let state = Arc::clone(&self.core);
        let created = py
            .detach(move || get_runtime().block_on(super::dispatch::run(&state, &call)))
            .map_err(|failure| native_error(&failure, &self.core.redactor))?;
        answer_tuple(py, created, &self.core)
    }

    // aresponses' awaitable route, handed back as a coroutine the caller awaits
    #[cfg_attr(test, mutants::skip)]
    fn aresponses<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let call = CallPayload::read(payload)
            .map_err(|error| native_error(&Failure::Convert(error), &self.core.redactor))?;
        future_into_py(py, answer(Arc::clone(&self.core), call))
    }

    // aresponses_api_with_mcp runs the same create over the same dispatch
    #[cfg_attr(test, mutants::skip)]
    fn aresponses_api_with_mcp<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let call = CallPayload::read(payload)
            .map_err(|error| native_error(&Failure::Convert(error), &self.core.redactor))?;
        future_into_py(py, answer(Arc::clone(&self.core), call))
    }
}

#[cfg_attr(test, mutants::skip)]
async fn answer(state: Arc<SessionState>, call: ResponsesCreateCall) -> PyResult<Py<PyAny>> {
    let created = super::dispatch::run(&state, &call)
        .await
        .map_err(|failure| native_error(&failure, &state.redactor))?;
    Python::attach(|attached| answer_tuple(attached, created, &state))
}

// The (kind, value) pair Python reads: the response body as JSON text, or the stream it iterates.
#[cfg_attr(test, mutants::skip)]
fn answer_tuple(py: Python<'_>, created: Created<()>, state: &SessionState) -> PyResult<Py<PyAny>> {
    let redactor = &state.redactor;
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
        Created::Live(live) => {
            let stream = live_stream(live, &state.catalog)
                .map_err(|failure| native_error(&failure, redactor))?;
            let handle = Py::new(py, stream)?;
            Ok(("stream", handle).into_pyobject(py)?.into_any().unbind())
        }
        Created::Synthetic(synthetic) => {
            let stream = synthetic_stream(synthetic, &state.catalog)
                .map_err(|failure| native_error(&failure, redactor))?;
            let handle = Py::new(py, stream)?;
            Ok(("stream", handle).into_pyobject(py)?.into_any().unbind())
        }
        Created::Chat(_) => Err(native_error(&Failure::Answer, redactor)),
    }
}

#[cfg_attr(test, mutants::skip)]
fn response_tuple<T>(py: Python<'_>, answer: &T) -> PyResult<Py<PyAny>>
where
    T: Serialize,
{
    let text = serde_json::to_string(answer)
        .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
    Ok(("response", text).into_pyobject(py)?.into_any().unbind())
}
