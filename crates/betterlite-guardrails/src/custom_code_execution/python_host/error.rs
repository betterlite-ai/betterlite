use std::panic::{AssertUnwindSafe, catch_unwind};

use pyo3::exceptions::{PyException, PyKeyboardInterrupt, PySystemExit};
use pyo3::panic::PanicException;
use pyo3::types::{PyAnyMethods as _, PyStringMethods as _, PyType};
use pyo3::{PyErr, PyResult, Python};

use crate::custom_code::runtime::{LoadFailure, RuntimeFailure};
use crate::custom_code_execution::execution::error::{
    ExecutionInterrupted, ExitKind, SandboxError, SandboxExit,
};

pub(crate) enum Raised {
    Interrupted,
    Exit(SandboxExit),
    Failed(String),
}

pub(crate) fn exception_text(py: Python<'_>, error: &PyErr) -> String {
    match error.value(py).str() {
        Ok(text) => text.to_string_lossy().into_owned(),
        Err(_) => error.to_string(),
    }
}

fn classify_exit(py: Python<'_>, error: &PyErr, message: String) -> Raised {
    if error.is_instance_of::<PySystemExit>(py) {
        return Raised::Exit(SandboxExit::system_exit(message));
    }
    if error.is_instance_of::<PyKeyboardInterrupt>(py) {
        return Raised::Exit(SandboxExit {
            kind: ExitKind::KeyboardInterrupt,
            message,
        });
    }
    if error.is_instance_of::<PyException>(py) {
        return Raised::Failed(message);
    }
    Raised::Exit(SandboxExit {
        kind: ExitKind::BaseException,
        message,
    })
}

pub(crate) fn classify(py: Python<'_>, interrupted: &Py<PyType>, error: &PyErr) -> Raised {
    if error.is_instance(py, interrupted.bind(py).as_any()) {
        return Raised::Interrupted;
    }
    let message = exception_text(py, error);
    if error.is_instance_of::<PanicException>(py) {
        return Raised::Exit(SandboxExit::panic(message));
    }
    classify_exit(py, error, message)
}

pub(crate) fn failure(py: Python<'_>, error: &PyErr) -> Raised {
    let message = exception_text(py, error);
    classify_exit(py, error, message)
}

pub(crate) fn python<T>(
    py: Python<'_>,
    interrupted: &Py<PyType>,
    result: PyResult<T>,
) -> Result<T, Raised> {
    result.map_err(|error| classify(py, interrupted, &error))
}

#[must_use]
pub(crate) fn interrupted_error(py: Python<'_>, interrupted: &Py<PyType>) -> PyErr {
    PyErr::from_type(interrupted.bind(py).clone(), ())
}

pub(crate) fn catch_unwind_value<T>(body: impl FnOnce() -> T) -> Result<T, SandboxExit> {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(value) => Ok(value),
        Err(payload) => {
            let message = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| {
                    payload
                        .downcast_ref::<&str>()
                        .map(|text| (*text).to_owned())
                })
                .unwrap_or_else(|| "the sandboxed code panicked".to_owned());
            Err(SandboxExit::panic(message))
        }
    }
}

pub(crate) fn guard_operation<T>(
    body: impl FnOnce() -> Result<T, Raised>,
) -> Result<T, SandboxError<RuntimeFailure>> {
    match catch_unwind_value(body) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(Raised::Interrupted)) => Err(SandboxError::Interrupted(ExecutionInterrupted)),
        Ok(Err(Raised::Exit(exit))) => Err(SandboxError::Exit(exit)),
        Ok(Err(Raised::Failed(message))) => Err(SandboxError::Failed(RuntimeFailure { message })),
        Err(exit) => Err(SandboxError::Exit(exit)),
    }
}

const fn as_load_error(error: SandboxError<RuntimeFailure>) -> SandboxError<LoadFailure> {
    match error {
        SandboxError::Interrupted(interrupted) => SandboxError::Interrupted(interrupted),
        SandboxError::Exit(exit) => SandboxError::Exit(exit),
        SandboxError::Failed(failure) => SandboxError::Failed(LoadFailure::Runtime(failure)),
    }
}

pub(crate) fn guard_load<T>(
    body: impl FnOnce() -> Result<T, Raised>,
) -> Result<T, SandboxError<LoadFailure>> {
    guard_operation(body).map_err(as_load_error)
}
