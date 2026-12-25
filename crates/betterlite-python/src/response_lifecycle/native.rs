use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::PyList;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};

use super::compact_operation::compact_operation;
use super::error::{Failure, native_error};
use super::input_items_operation::read_input_items_operation;
use super::retrieve_operation::read_retrieve_operation;
use super::session::LifecycleCore;
use super::write_operation::{WriteKind, write_operation};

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

    // the sync route: one call on the runtime, blocking this thread with the GIL released
    #[cfg_attr(test, mutants::skip)]
    fn get_response(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        let owned = payload.to_owned();
        let core = Arc::clone(&self.core);
        py.detach(move || get_runtime().block_on(run(&core, Operation::Get, &owned)))
            .map_err(|failure| native_error(&failure, &self.core.redactor))
    }

    // the awaitable route, handed back as a coroutine the caller awaits
    #[cfg_attr(test, mutants::skip)]
    fn aget_response<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let owned = payload.to_owned();
        let core = Arc::clone(&self.core);
        future_into_py(py, answer(core, Operation::AGet, owned))
    }

    #[cfg_attr(test, mutants::skip)]
    fn delete_response(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        let owned = payload.to_owned();
        let core = Arc::clone(&self.core);
        py.detach(move || get_runtime().block_on(run(&core, Operation::Delete, &owned)))
            .map_err(|failure| native_error(&failure, &self.core.redactor))
    }

    #[cfg_attr(test, mutants::skip)]
    fn adelete_response<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let owned = payload.to_owned();
        let core = Arc::clone(&self.core);
        future_into_py(py, answer(core, Operation::ADelete, owned))
    }

    #[cfg_attr(test, mutants::skip)]
    fn cancel_response(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        let owned = payload.to_owned();
        let core = Arc::clone(&self.core);
        py.detach(move || get_runtime().block_on(run(&core, Operation::Cancel, &owned)))
            .map_err(|failure| native_error(&failure, &self.core.redactor))
    }

    #[cfg_attr(test, mutants::skip)]
    fn acancel_response<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let owned = payload.to_owned();
        let core = Arc::clone(&self.core);
        future_into_py(py, answer(core, Operation::ACancel, owned))
    }

    #[cfg_attr(test, mutants::skip)]
    fn list_input_items(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        let owned = payload.to_owned();
        let core = Arc::clone(&self.core);
        py.detach(move || get_runtime().block_on(run(&core, Operation::InputItems, &owned)))
            .map_err(|failure| native_error(&failure, &self.core.redactor))
    }

    #[cfg_attr(test, mutants::skip)]
    fn alist_input_items<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let owned = payload.to_owned();
        let core = Arc::clone(&self.core);
        future_into_py(py, answer(core, Operation::AInputItems, owned))
    }

    #[cfg_attr(test, mutants::skip)]
    fn compact_response(
        &self,
        py: Python<'_>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        let owned = payload.to_owned();
        let core = Arc::clone(&self.core);
        py.detach(move || get_runtime().block_on(run(&core, Operation::Compact, &owned)))
            .map_err(|failure| native_error(&failure, &self.core.redactor))
    }

    #[cfg_attr(test, mutants::skip)]
    fn acompact_response<'py>(
        &self,
        py: Python<'py>,
        payload: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let owned = payload.to_owned();
        let core = Arc::clone(&self.core);
        future_into_py(py, answer(core, Operation::ACompact, owned))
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

#[cfg_attr(test, mutants::skip)]
async fn answer(core: Arc<LifecycleCore>, operation: Operation, text: String) -> PyResult<String> {
    run(&core, operation, &text)
        .await
        .map_err(|failure| native_error(&failure, &core.redactor))
}

#[cfg_attr(test, mutants::skip)]
async fn run(core: &LifecycleCore, operation: Operation, text: &str) -> Result<String, Failure> {
    match operation {
        Operation::Get => read_retrieve_operation(core, text, false).await,
        Operation::AGet => read_retrieve_operation(core, text, true).await,
        Operation::Delete => write_operation(core, text, WriteKind::Delete).await,
        Operation::ADelete => write_operation(core, text, WriteKind::ADelete).await,
        Operation::Cancel => write_operation(core, text, WriteKind::Cancel).await,
        Operation::ACancel => write_operation(core, text, WriteKind::ACancel).await,
        Operation::InputItems => read_input_items_operation(core, text, false).await,
        Operation::AInputItems => read_input_items_operation(core, text, true).await,
        Operation::Compact => compact_operation(core, text, false).await,
        Operation::ACompact => compact_operation(core, text, true).await,
    }
}
