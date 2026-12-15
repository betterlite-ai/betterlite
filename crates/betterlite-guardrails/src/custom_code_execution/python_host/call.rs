use std::sync::{Arc, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_pyhost::json_values;
use pyo3::types::PyAnyMethods as _;
use pyo3::{Bound, Py, Python};

use crate::custom_code::runtime::PendingCall;

use super::coroutine::{CoroutineDriver, HttpDriver};
use super::error::{Raised, python};
use super::primitives::HttpAwaitable;
use super::runtime::Runtime;

pub(crate) enum Invocation {
    Value(GuardrailValue),
    Pending(PendingCall),
}

pub(crate) fn invoke(
    runtime: &Arc<Runtime>,
    apply_guardrail: &Py<PyAny>,
    inputs: GuardrailValue,
    request_data: GuardrailValue,
    input_type: &str,
) -> Result<Invocation, Raised> {
    runtime.host.attach(|py| -> Result<Invocation, Raised> {
        let inputs_object = guardrail_to_object(py, runtime, inputs)?;
        let request_object = guardrail_to_object(py, runtime, request_data)?;
        let returned = python(
            py,
            &runtime.interrupted,
            apply_guardrail
                .bind(py)
                .call1((inputs_object, request_object, input_type)),
        )?;
        invocation_for(py, runtime, &returned)
    })
}

fn invocation_for(
    py: Python<'_>,
    runtime: &Arc<Runtime>,
    returned: &Bound<'_, PyAny>,
) -> Result<Invocation, Raised> {
    let coroutine = python(
        py,
        &runtime.interrupted,
        runtime.iscoroutine.bind(py).call1((returned,)),
    )?;
    if python(py, &runtime.interrupted, coroutine.is_truthy())? {
        let awaitable = python(py, &runtime.interrupted, returned.call_method0("__await__"))?;
        let wrapper = python(py, &runtime.interrupted, awaitable.try_iter())?;
        let driver = CoroutineDriver::new(Arc::clone(runtime), wrapper.unbind(), py);
        return Ok(Invocation::Pending(Box::pin(driver)));
    }
    if let Ok(http_awaitable) = returned.cast::<HttpAwaitable>() {
        let driver = pending_http_driver(runtime, http_awaitable)?;
        return Ok(Invocation::Pending(Box::pin(driver)));
    }
    let value = guardrail_from_object(returned).map_err(Raised::Failed)?;
    Ok(Invocation::Value(value))
}

fn pending_http_driver(
    runtime: &Arc<Runtime>,
    awaitable: &Bound<'_, HttpAwaitable>,
) -> Result<HttpDriver, Raised> {
    let future = awaitable
        .borrow()
        .pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .ok_or_else(|| {
            Raised::Failed(
                "custom code returned an HTTP primitive that was already awaited".to_owned(),
            )
        })?;
    Ok(HttpDriver::new(Arc::clone(runtime), future))
}

fn guardrail_to_object<'py>(
    py: Python<'py>,
    runtime: &Runtime,
    value: GuardrailValue,
) -> Result<Bound<'py, PyAny>, Raised> {
    let encoded = serde_json::to_value(value).map_err(|error| {
        Raised::Failed(format!("guardrail value could not be encoded: {error}"))
    })?;
    python(
        py,
        &runtime.interrupted,
        json_values::to_object(py, &encoded),
    )
}

pub(crate) fn guardrail_from_object(object: &Bound<'_, PyAny>) -> Result<GuardrailValue, String> {
    let encoded = json_values::from_object(object).map_err(|error| error.to_string())?;
    serde_json::from_value::<GuardrailValue>(encoded).map_err(|error| error.to_string())
}
