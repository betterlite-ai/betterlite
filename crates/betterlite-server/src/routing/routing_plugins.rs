use std::collections::BTreeMap;
use std::ffi::CStr;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_pyhost::call_error::{CallError, PythonError};
use betterlite_pyhost::callable_handle::CallableHandle;
use betterlite_pyhost::host::PythonHost;
use betterlite_router::routing_plugins::error::PluginCallError;
use betterlite_router::routing_plugins::{
    ClassifierPlugin, RoutingContext, RoutingPlugin, Verdict,
};
use betterlite_server_management::python_hooks::deadline::HOOK_DEADLINE;
use betterlite_server_management::python_hooks::slots::LoadedHook;
use pyo3::types::{PyAnyMethods as _, PyDict, PyModule, PyTypeMethods as _};
use pyo3::{Bound, Py, PyAny, PyErr, PyResult, Python};

mod tests;

// run_coroutine_threadsafe translates cancellation between asyncio and concurrent.futures, so preserve the original exception as data.
const INVOKE: &CStr = c"async def invoke(method, context):\n    try:\n        return True, await method(context)\n    except BaseException as error:\n        return False, error\n";

pub struct PythonPlugin {
    pub hook: LoadedHook,
}

impl PythonPlugin {
    async fn call<T, R>(
        &self,
        method: &str,
        context: &RoutingContext,
        deadline: Duration,
        read: R,
    ) -> Result<T, PluginCallError>
    where
        T: Send + 'static,
        R: for<'py> FnOnce(&Bound<'py, PyAny>) -> PyResult<T> + Send + 'static,
    {
        let payload =
            serde_json::to_string(context).map_err(|_error| PluginCallError::Unavailable)?;
        let host = &self.hook.host;
        let tracker = &self.hook.tracker;
        let Some(handler) = self.hook.object.method(host, method) else {
            return Err(PluginCallError::Unavailable);
        };
        let (guard, built) = tracker
            .run(host, deadline, move |py| {
                prepare(py, &payload).map_err(|error| PythonError::from_pyerr(py, &error))
            })
            .await
            .map_err(|_error| PluginCallError::Unavailable)?
            .map_err(|error| exception_outcome(host, &error))?;
        let args = vec![handler.object, built];
        let answer = guard
            .call_raw(host, tracker, deadline, args, BTreeMap::new())
            .await
            .map_err(|error| match error {
                CallError::TimedOut { .. } => PluginCallError::TimedOut,
                CallError::Python(raised) => exception_outcome(host, &raised),
                CallError::Value(_) | CallError::Work(_) => PluginCallError::Unavailable,
            })?;
        tracker
            .run(host, deadline, move |py| {
                unpack(answer.bind(py))
                    .and_then(|value| read(&value))
                    .map_err(|error| PythonError::from_pyerr(py, &error))
            })
            .await
            .map_err(|_error| PluginCallError::Unavailable)?
            .map_err(|error| exception_outcome(host, &error))
    }
}

#[async_trait]
impl RoutingPlugin for PythonPlugin {
    async fn run(&self, context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
        self.call("run", context, HOOK_DEADLINE, reply_json).await
    }
}

#[async_trait]
impl ClassifierPlugin for PythonPlugin {
    async fn classify(
        &self,
        context: &RoutingContext,
        deadline: Duration,
    ) -> Result<Verdict, PluginCallError> {
        self.call("classify", context, deadline, verdict).await
    }
}

// The embedded interpreter may lack the wheel, so the five fields travel as a SimpleNamespace.
fn prepare(py: Python<'_>, payload: &str) -> PyResult<(CallableHandle, Py<PyAny>)> {
    let fields = py.import("json")?.call_method1("loads", (payload,))?;
    let namespace = py.import("types")?.getattr("SimpleNamespace")?;
    let context = namespace.call((), Some(fields.cast::<PyDict>()?))?;
    let module = PyModule::from_code(py, INVOKE, c"<routing-plugin>", c"_betterlite_routing")?;
    let guard = CallableHandle {
        object: module.getattr("invoke")?.unbind(),
        is_async: true,
    };
    Ok((guard, context.unbind()))
}

fn unpack<'py>(answer: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let (success, value) = answer.extract::<(bool, Bound<'py, PyAny>)>()?;
    if success {
        Ok(value)
    } else {
        Err(PyErr::from_value(value))
    }
}

fn reply_json(reply: &Bound<'_, PyAny>) -> PyResult<Vec<u8>> {
    let fields = reply.getattr("__dict__")?;
    let json = reply.py().import("json")?;
    let encoded = json.call_method1("dumps", (fields,))?;
    Ok(encoded.extract::<String>()?.into_bytes())
}

fn verdict(value: &Bound<'_, PyAny>) -> PyResult<Verdict> {
    if value.is_none() {
        return Ok(Verdict::Declined);
    }
    match value.extract::<String>() {
        Ok(label) => Ok(Verdict::Tier(label)),
        Err(_not_text) => Ok(Verdict::NotText {
            type_name: value.get_type().name()?.extract()?,
        }),
    }
}

// Only the exception's class leaves Python because the message may carry the prompt or a credential.
fn exception_outcome(host: &PythonHost, error: &PythonError) -> PluginCallError {
    if error.is_instance_of(host, "asyncio.CancelledError") {
        return PluginCallError::Cancelled;
    }
    PluginCallError::Raised {
        class: format!("{}.{}", error.module, error.type_name),
    }
}
