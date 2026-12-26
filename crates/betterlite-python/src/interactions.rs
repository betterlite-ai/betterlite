mod bridge;
mod convert;
mod dispatch;
mod logging;
mod session;
mod stream;
mod tests;
use self::convert::{Call, ErrorPayload};
use self::dispatch::Action;
use self::session::Session;
use self::stream::NativeInteractionsStream;
use crate::completion::error::NativeError;
use betterlite_error::error::{ErrorClass, details::ResponseDetails};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use std::fmt::Display;
use std::sync::Arc;
pyo3::create_exception!(betterlite_native, NativeInteractionsError, NativeError);
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<NativeInteractionsSession>()?;
    module.add_class::<NativeInteractionsStream>()?;
    module.add(
        "NativeInteractionsError",
        module.py().get_type::<NativeInteractionsError>(),
    )
}
fn invalid<E>(error: E) -> PyErr
where
    E: Display,
{
    let details = ResponseDetails::<400>::for_provider(
        format!("invalid interaction request: {error}"),
        None,
        "",
    );
    provider(&ErrorClass::BadRequest(Box::new(details)))
}
fn provider(class: &ErrorClass) -> PyErr {
    match serde_json::to_string(&ErrorPayload::from(class)) {
        Ok(text) => NativeInteractionsError::new_err(text),
        Err(error) => PyRuntimeError::new_err(error.to_string()),
    }
}
type Blobs = Vec<Vec<u8>>;
fn parse(payload: &str, blobs: &[Vec<u8>]) -> PyResult<Call> {
    if !blobs.is_empty() {
        return Err(invalid("files are not supported"));
    }
    serde_json::from_str(payload).map_err(invalid)
}
#[pyclass(module = "betterlite._native")]
struct NativeInteractionsSession {
    inner: Arc<Session>,
}
macro_rules! methods {
    ($( $name:ident, $async_name:ident, $action:ident );*) => {
        #[pymethods]
        impl NativeInteractionsSession {
            #[new]
            fn new(py: Python<'_>, settings: &str) -> PyResult<Self> {
                let inner = py.detach(|| session::build(settings))?;
                Ok(Self { inner: Arc::new(inner) })
            }

            fn create(&self, py: Python<'_>, payload: &str, blobs: Blobs) -> PyResult<Py<PyAny>> {
                let call = parse(payload, &blobs)?;
                py.detach(|| get_runtime().block_on(self.inner.create(call)))
            }

            fn acreate<'py>(
                &self, py: Python<'py>, payload: &str, blobs: Blobs,
            ) -> PyResult<Bound<'py, PyAny>> {
                let call = parse(payload, &blobs)?;
                let session = Arc::clone(&self.inner);
                future_into_py(py, async move { Box::pin(session.create(call)).await })
            }

            $(
                fn $name(&self, py: Python<'_>, payload: &str, blobs: Blobs) -> PyResult<String> {
                    let call = parse(payload, &blobs)?;
                    py.detach(|| get_runtime().block_on(self.inner.item(call, Action::$action)))
                }

                fn $async_name<'py>(
                    &self, py: Python<'py>, payload: &str, blobs: Blobs,
                ) -> PyResult<Bound<'py, PyAny>> {
                    let call = parse(payload, &blobs)?;
                    let session = Arc::clone(&self.inner);
                    future_into_py(py, async move {
                        Box::pin(session.item(call, Action::$action)).await
                    })
                }
            )*
        }
    };
}
methods!(get, aget, Get; delete, adelete, Delete; cancel, acancel, Cancel);
