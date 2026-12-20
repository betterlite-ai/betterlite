use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use betterlite_pyhost::json_values::{self, JsonValue as HostJsonValue};
use indexmap::IndexMap;
use pyo3::exceptions::{PyRuntimeError, PyStopIteration, PyTypeError};
use pyo3::types::{PyAny, PyAnyMethods as _, PyDict, PyTuple, PyTupleMethods as _};
use pyo3::{Bound, Py, PyErr, PyResult, Python, pyclass, pymethods};

use crate::primitives::call::{PrimitiveOutput, Primitives};
use crate::primitives::error::PrimitiveError;
use crate::primitives::http::transport::OutboundHttp;
use crate::primitives::json_value::JsonValue as PrimitiveJsonValue;
use crate::primitives::registry::Primitive;

pub(crate) type PrimitiveFuture =
    Pin<Box<dyn Future<Output = Result<PrimitiveOutput, PrimitiveError>> + Send>>;

pub(crate) trait PrimitiveCaller: Send + Sync {
    fn call(
        &self,
        primitive: Primitive,
        positional: Vec<PrimitiveJsonValue>,
        named: IndexMap<String, PrimitiveJsonValue>,
    ) -> PrimitiveFuture;
}

pub(crate) struct PrimitivesCaller<T> {
    pub(crate) primitives: Arc<Primitives<T>>,
}

impl<T> PrimitiveCaller for PrimitivesCaller<T>
where
    T: OutboundHttp + Send + 'static,
{
    fn call(
        &self,
        primitive: Primitive,
        positional: Vec<PrimitiveJsonValue>,
        named: IndexMap<String, PrimitiveJsonValue>,
    ) -> PrimitiveFuture {
        let primitives = Arc::clone(&self.primitives);
        Box::pin(async move { primitives.call(primitive, positional, named).await })
    }
}

pub(crate) fn primitive_function(
    py: Python<'_>,
    primitive: Primitive,
    caller: &Arc<dyn PrimitiveCaller>,
) -> PyResult<Py<PyAny>> {
    let function = PrimitiveFunction {
        primitive,
        caller: Arc::clone(caller),
    };
    Ok(Py::new(py, function)?.into_any())
}

fn host_to_primitive(value: HostJsonValue) -> PrimitiveJsonValue {
    match value {
        HostJsonValue::Null => PrimitiveJsonValue::Null,
        HostJsonValue::Bool(flag) => PrimitiveJsonValue::Bool(flag),
        HostJsonValue::Number(number) => PrimitiveJsonValue::Number(number),
        HostJsonValue::String(text) => PrimitiveJsonValue::String(text),
        HostJsonValue::Array(items) => {
            PrimitiveJsonValue::Array(items.into_iter().map(host_to_primitive).collect())
        }
        HostJsonValue::Object(entries) => PrimitiveJsonValue::Object(
            entries
                .into_iter()
                .map(|(key, item)| (key, host_to_primitive(item)))
                .collect(),
        ),
    }
}

fn positional_arguments(args: &Bound<'_, PyTuple>) -> PyResult<Vec<PrimitiveJsonValue>> {
    let mut positional = Vec::with_capacity(args.len());
    for item in args {
        let value = json_values::from_object(&item)?;
        positional.push(host_to_primitive(value));
    }
    Ok(positional)
}

fn named_arguments(
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<IndexMap<String, PrimitiveJsonValue>> {
    let mut named = IndexMap::new();
    let Some(entries) = kwargs else {
        return Ok(named);
    };
    for (key, raw_value) in entries {
        let name = key.extract::<String>()?;
        let value = json_values::from_object(&raw_value)?;
        drop(named.insert(name, host_to_primitive(value)));
    }
    Ok(named)
}

fn poll_ready(py: Python<'_>, future: &mut PrimitiveFuture) -> PyResult<Py<PyAny>> {
    let mut context = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut context) {
        Poll::Ready(Ok(output)) => output_to_object(py, &output),
        Poll::Ready(Err(error)) => Err(primitive_error(&error)),
        Poll::Pending => Err(PyRuntimeError::new_err(
            "a synchronous primitive did not finish at once",
        )),
    }
}

pub(crate) fn output_to_object(py: Python<'_>, output: &PrimitiveOutput) -> PyResult<Py<PyAny>> {
    let value = serde_json::to_value(output).map_err(|error| {
        PyRuntimeError::new_err(format!(
            "the primitive result could not be encoded: {error}"
        ))
    })?;
    let object = json_values::to_object(py, &value)?;
    Ok(object.unbind())
}

fn primitive_error(error: &PrimitiveError) -> PyErr {
    match error {
        PrimitiveError::TooManyArguments { .. }
        | PrimitiveError::DuplicateArgument { .. }
        | PrimitiveError::Arguments { .. } => PyTypeError::new_err(error.to_string()),
        PrimitiveError::Encode { .. }
        | PrimitiveError::CodePattern { .. }
        | PrimitiveError::UrlPattern { .. } => PyRuntimeError::new_err(error.to_string()),
    }
}

#[pyclass(module = "betterlite.guardrails.custom_code")]
pub(crate) struct PrimitiveFunction {
    primitive: Primitive,
    caller: Arc<dyn PrimitiveCaller>,
}

#[pymethods]
impl PrimitiveFunction {
    #[pyo3(signature = (*args, **kwargs))]
    fn __call__(
        &self,
        py: Python<'_>,
        args: &Bound<'_, PyTuple>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Py<PyAny>> {
        let positional = positional_arguments(args)?;
        let named = named_arguments(kwargs)?;
        let mut future = self.caller.call(self.primitive, positional, named);
        match self.primitive {
            Primitive::Http(_) => {
                let pending = HttpAwaitable {
                    pending: Mutex::new(Some(future)),
                };
                Ok(Py::new(py, pending)?.into_any())
            }
            Primitive::Action(_)
            | Primitive::Regex(_)
            | Primitive::Json(_)
            | Primitive::Url(_)
            | Primitive::Code(_)
            | Primitive::Substring(_)
            | Primitive::Text(_) => poll_ready(py, &mut future),
        }
    }
}

#[pyclass(module = "betterlite.guardrails.custom_code")]
pub(crate) struct HttpAwaitable {
    pub(crate) pending: Mutex<Option<PrimitiveFuture>>,
}

#[pymethods]
impl HttpAwaitable {
    // ast-grep-ignore: no-one-line-functions - Python's await protocol requires __await__ to return the awaitable's iterator
    const fn __await__(self_: Py<Self>) -> Py<Self> {
        self_
    }

    // ast-grep-ignore: no-one-line-functions - Python's await protocol requires __next__ to hand back the awaitable itself
    const fn __next__(self_: Py<Self>) -> Py<Self> {
        self_
    }

    fn send(&self, value: Py<PyAny>) -> PyResult<Py<PyAny>> {
        let still_pending = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if still_pending {
            return Err(PyRuntimeError::new_err(
                "the HTTP primitive result was sent before it was awaited",
            ));
        }
        Err(PyStopIteration::new_err((value,)))
    }
}
