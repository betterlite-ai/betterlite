use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::PyList;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};

use super::error::{Failure, native_error};
use super::operations;
use super::session::LifecycleCore;

// One Python lifecycle session: the environment, the clients and the redactor every call of it owns.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeResponseLifecycleSession {
    core: Arc<LifecycleCore>,
}

#[pymethods]
impl NativeResponseLifecycleSession {
    // building a session parses the catalog and the clients, so the calling thread's GIL is released
    #[new]
    #[cfg_attr(test, mutants::skip)]
    fn new(py: Python<'_>, settings: &str) -> PyResult<Self> {
        let owned = settings.to_owned();
        let core = py.detach(move || LifecycleCore::build(&owned))?;
        Ok(Self {
            core: Arc::new(core),
        })
    }

    #[cfg_attr(test, mutants::skip)]
    fn get_response(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        blocking(py, self, Operation::Get, payload)
    }

    #[cfg_attr(test, mutants::skip)]
    fn aget_response<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        awaiting(py, self, Operation::AGet, payload)
    }

    #[cfg_attr(test, mutants::skip)]
    fn delete_response(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        blocking(py, self, Operation::Delete, payload)
    }

    #[cfg_attr(test, mutants::skip)]
    fn adelete_response<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        awaiting(py, self, Operation::ADelete, payload)
    }

    #[cfg_attr(test, mutants::skip)]
    fn cancel_response(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        blocking(py, self, Operation::Cancel, payload)
    }

    #[cfg_attr(test, mutants::skip)]
    fn acancel_response<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        awaiting(py, self, Operation::ACancel, payload)
    }

    #[cfg_attr(test, mutants::skip)]
    fn list_input_items(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        blocking(py, self, Operation::InputItems, payload)
    }

    #[cfg_attr(test, mutants::skip)]
    fn alist_input_items<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        awaiting(py, self, Operation::AInputItems, payload)
    }

    #[cfg_attr(test, mutants::skip)]
    fn compact_response(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        blocking(py, self, Operation::Compact, payload)
    }

    #[cfg_attr(test, mutants::skip)]
    fn acompact_response<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        awaiting(py, self, Operation::ACompact, payload)
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Get,
    AGet,
    Delete,
    ADelete,
    Cancel,
    ACancel,
    InputItems,
    AInputItems,
    Compact,
    ACompact,
}

// The sync route: one call on the runtime, blocking this thread with the GIL released.
#[cfg_attr(test, mutants::skip)]
fn blocking(
    py: Python<'_>,
    session: &NativeResponseLifecycleSession,
    operation: Operation,
    payload: &str,
) -> PyResult<String> {
    let owned = payload.to_owned();
    let core = Arc::clone(&session.core);
    py.detach(move || get_runtime().block_on(run(&core, operation, &owned)))
        .map_err(|failure| native_error(&failure, &session.core.redactor))
}

// The awaitable route, handed back as a coroutine the caller awaits.
#[cfg_attr(test, mutants::skip)]
fn awaiting<'py>(
    py: Python<'py>,
    session: &NativeResponseLifecycleSession,
    operation: Operation,
    payload: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let owned = payload.to_owned();
    future_into_py(py, answer(Arc::clone(&session.core), operation, owned))
}

#[cfg_attr(test, mutants::skip)]
async fn answer(core: Arc<LifecycleCore>, operation: Operation, text: String) -> PyResult<String> {
    run(&core, operation, &text)
        .await
        .map_err(|failure| native_error(&failure, &core.redactor))
}

#[cfg_attr(test, mutants::skip)]
async fn run(core: &LifecycleCore, operation: Operation, text: &str) -> Result<String, Failure> {
    match operation {
        Operation::Get => operations::get_response(core, text).await,
        Operation::AGet => operations::aget_response(core, text).await,
        Operation::Delete => operations::delete_response(core, text).await,
        Operation::ADelete => operations::adelete_response(core, text).await,
        Operation::Cancel => operations::cancel_response(core, text).await,
        Operation::ACancel => operations::acancel_response(core, text).await,
        Operation::InputItems => operations::list_input_items(core, text).await,
        Operation::AInputItems => operations::alist_input_items(core, text).await,
        Operation::Compact => operations::compact_response(core, text).await,
        Operation::ACompact => operations::acompact_response(core, text).await,
    }
}
