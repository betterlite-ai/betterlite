use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_pyhost::call_error::{CallError, PythonError};
use betterlite_pyhost::hook_object::{HookError, RawMethodCall};
use betterlite_router::routing_plugins::error::PluginCallError;
use betterlite_router::routing_plugins::{
    ClassifierPlugin, RoutingContext, RoutingPlugin, Verdict,
};
use betterlite_server_management::python_hooks::deadline::HOOK_DEADLINE;
use betterlite_server_management::python_hooks::slots::LoadedHook;
use pyo3::types::{PyAnyMethods as _, PyDict, PyTypeMethods as _};
use pyo3::{Py, PyAny, PyResult, Python};

mod tests;

// One operator plugin B8587 loaded; the router sees it only through the two plugin ports.
pub struct PythonPlugin {
    pub hook: LoadedHook,
}

impl PythonPlugin {
    // the context goes in as an attribute namespace, so the plugin reads and mutates fields as on LiteLLM's RoutingContext
    async fn call(
        &self,
        method: &str,
        context: &RoutingContext,
        deadline: Duration,
    ) -> Result<Py<PyAny>, PluginCallError> {
        let payload =
            serde_json::to_string(context).map_err(|_error| PluginCallError::Unavailable)?;
        let built = self
            .hook
            .tracker
            .run(&self.hook.host, deadline, move |py| {
                context_object(py, &payload)
                    .map_err(|error| python_failure(&PythonError::from_pyerr(py, &error)))
            })
            .await
            .map_err(|_error| PluginCallError::Unavailable)??;
        let call = RawMethodCall {
            name: method,
            args: vec![built],
            kwargs: BTreeMap::new(),
        };
        self.hook
            .object
            .call_method_raw(&self.hook.host, &self.hook.tracker, deadline, call)
            .await
            .map_err(failure)
    }
}

#[async_trait]
impl RoutingPlugin for PythonPlugin {
    async fn run(&self, context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
        let reply = self.call("run", context, HOOK_DEADLINE).await?;
        let dumped = self
            .hook
            .tracker
            .run(&self.hook.host, HOOK_DEADLINE, move |py| {
                reply
                    .bind(py)
                    .getattr("__dict__")
                    .and_then(|fields| py.import("json")?.call_method1("dumps", (fields,)))
                    .and_then(|json| json.extract::<String>())
                    .map_err(|error| python_failure(&PythonError::from_pyerr(py, &error)))
            })
            .await
            .map_err(|_error| PluginCallError::Unavailable)??;
        Ok(dumped.into_bytes())
    }
}

#[async_trait]
impl ClassifierPlugin for PythonPlugin {
    async fn classify(
        &self,
        context: &RoutingContext,
        deadline: Duration,
    ) -> Result<Verdict, PluginCallError> {
        let answer = self.call("classify", context, deadline).await?;
        self.hook
            .tracker
            .run(&self.hook.host, deadline, move |py| {
                let value = answer.bind(py);
                if value.is_none() {
                    return Verdict::Declined;
                }
                match value.extract::<String>() {
                    Ok(label) => Verdict::Tier(label),
                    Err(_not_text) => Verdict::NotText {
                        type_name: value
                            .get_type()
                            .name()
                            .map(|name| ToString::to_string(&name))
                            .unwrap_or_default(),
                    },
                }
            })
            .await
            .map_err(|_error| PluginCallError::Unavailable)
    }
}

// the proxy's Python may lack the betterlite wheel, so the context is a SimpleNamespace of the decoded fields
fn context_object(py: Python<'_>, payload: &str) -> PyResult<Py<PyAny>> {
    let fields = py.import("json")?.call_method1("loads", (payload,))?;
    let namespace = py.import("types")?.getattr("SimpleNamespace")?;
    Ok(namespace.call((), Some(fields.cast::<PyDict>()?))?.unbind())
}

// only the exception's class leaves Python: its message may carry the prompt or a credential
fn python_failure(error: &PythonError) -> PluginCallError {
    if error.type_name == "CancelledError" {
        return PluginCallError::Cancelled;
    }
    PluginCallError::Raised {
        class: format!("{}.{}", error.module, error.type_name),
    }
}

fn failure(error: HookError) -> PluginCallError {
    match error {
        HookError::Call(CallError::TimedOut { .. }) => PluginCallError::TimedOut,
        HookError::Call(CallError::Python(python)) | HookError::Python(python) => {
            python_failure(&python)
        }
        HookError::Call(CallError::Value(_) | CallError::Work(_))
        | HookError::NoSuchMethod { .. }
        | HookError::NotClass { .. }
        | HookError::ArgumentsNotObject { .. } => PluginCallError::Unavailable,
    }
}
