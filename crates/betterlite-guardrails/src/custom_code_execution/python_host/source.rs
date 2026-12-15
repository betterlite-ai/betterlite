use std::sync::Arc;

use betterlite_pyhost::host::PythonHost;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("the Python interpreter is unavailable: {message}")]
pub struct InterpreterUnavailable {
    pub message: String,
}

impl InterpreterUnavailable {
    #[must_use]
    pub const fn new(message: String) -> Self {
        Self { message }
    }
}

pub trait InterpreterSource: Send + Sync {
    fn interpreter(&self) -> Result<PythonHost, InterpreterUnavailable>;
}

impl<S> InterpreterSource for Arc<S>
where
    S: InterpreterSource + ?Sized,
{
    fn interpreter(&self) -> Result<PythonHost, InterpreterUnavailable> {
        let inner: &S = self;
        inner.interpreter()
    }
}
