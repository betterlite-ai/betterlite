use std::panic::{AssertUnwindSafe, catch_unwind};

use betterlite_pyhost::json_values::ValueError;
use pyo3::exceptions::{PyException, PyKeyboardInterrupt, PySystemExit};
use pyo3::panic::PanicException;
use pyo3::types::{PyAnyMethods as _, PyStringMethods as _, PyType};
use pyo3::{PyErr, PyResult, Python};
use thiserror::Error;

use crate::custom_code::runtime::{LoadFailure, RuntimeFailure};
use crate::custom_code_execution::execution::error::{
    ExecutionInterrupted, ExitKind, SandboxError, SandboxExit,
};

pub(crate) enum Raised {
    Interrupted,
    Exit(SandboxExit),
    Failed(String),
    Decode(DecodeFailure),
}

#[derive(Debug, Error)]
pub(crate) enum DecodeFailure {
    #[error("the guardrail value has no JSON form: {0}")]
    Python(#[from] ValueError),
    #[error("the guardrail value does not match the expected shape: {0}")]
    Shape(#[from] serde_json::Error),
}

pub(crate) fn exception_text(py: Python<'_>, error: &PyErr) -> String {
    match error.value(py).str() {
        Ok(text) => text.to_string_lossy().into_owned(),
        Err(_) => error.to_string(),
    }
}

pub(crate) fn classify_exit(py: Python<'_>, error: &PyErr, message: String) -> Raised {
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

pub(crate) fn checked<T>(
    py: Python<'_>,
    interrupted: &Py<PyType>,
    result: PyResult<T>,
) -> Result<T, Raised> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => Err(classify(py, interrupted, &error)),
    }
}

pub(crate) fn catch_panic<T, F>(body: F) -> Result<T, SandboxExit>
where
    F: FnOnce() -> T,
{
    catch_unwind(AssertUnwindSafe(body)).map_err(|payload| {
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
            })
            .unwrap_or_else(|| "the sandboxed code panicked".to_owned());
        SandboxExit::panic(message)
    })
}

pub(crate) fn guard_operation<T, F>(body: F) -> Result<T, SandboxError<RuntimeFailure>>
where
    F: FnOnce() -> Result<T, Raised>,
{
    match catch_panic(body) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(Raised::Interrupted)) => Err(SandboxError::Interrupted(ExecutionInterrupted)),
        Ok(Err(Raised::Exit(exit))) | Err(exit) => Err(SandboxError::Exit(exit)),
        Ok(Err(Raised::Failed(message))) => Err(SandboxError::Failed(RuntimeFailure { message })),
        Ok(Err(Raised::Decode(failure))) => Err(SandboxError::Failed(RuntimeFailure {
            message: failure.to_string(),
        })),
    }
}

pub(crate) const fn as_load_error(
    error: SandboxError<RuntimeFailure>,
) -> SandboxError<LoadFailure> {
    match error {
        SandboxError::Interrupted(interrupted) => SandboxError::Interrupted(interrupted),
        SandboxError::Exit(exit) => SandboxError::Exit(exit),
        SandboxError::Failed(failure) => SandboxError::Failed(LoadFailure::Runtime(failure)),
    }
}
