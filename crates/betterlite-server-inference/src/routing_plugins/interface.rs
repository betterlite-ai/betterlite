use betterlite_pyhost::call_error::{CallError, PythonError};
use betterlite_server_management::python_hooks::deadline::LOAD_DEADLINE;
use betterlite_server_management::python_hooks::slots::LoadedHook;
use pyo3::types::PyAnyMethods as _;
use pyo3::{Bound, PyAny, PyResult, Python};

use super::PluginResolveError;

pub(super) async fn invalid_repr(
    hook: &LoadedHook,
    method: &'static str,
) -> Result<Option<String>, PluginResolveError> {
    let object = hook
        .host
        .attach(|py| hook.object.loaded.object.clone_ref(py));
    let inspected = hook
        .tracker
        .run(&hook.host, LOAD_DEADLINE, move |py| {
            check_method(py, object.bind(py), method)
                .map_err(|error| PythonError::from_pyerr(py, &error))
        })
        .await;
    match inspected {
        Ok(Ok(repr)) => Ok(repr),
        Ok(Err(source)) => Err(PluginResolveError::Inspect {
            path: hook.value.clone(),
            source: Box::new(CallError::Python(source)),
        }),
        Err(source) => Err(PluginResolveError::Inspect {
            path: hook.value.clone(),
            source: Box::new(CallError::Work(source)),
        }),
    }
}

fn check_method(
    py: Python<'_>,
    object: &Bound<'_, PyAny>,
    method: &str,
) -> PyResult<Option<String>> {
    if let Some(attribute) = object.getattr_opt(method)? {
        let is_async = py
            .import("inspect")?
            .call_method1("iscoroutinefunction", (attribute,))?
            .extract::<bool>()?;
        if is_async {
            return Ok(None);
        }
    }
    object.repr()?.extract::<String>().map(Some)
}

#[derive(Clone, Copy)]
pub(super) enum PluginKind {
    Routing,
    Classifier,
}

pub(super) async fn require_interface(
    hook: &LoadedHook,
    label: &str,
    kind: PluginKind,
) -> Result<(), PluginResolveError> {
    let method = match kind {
        PluginKind::Routing => "run",
        PluginKind::Classifier => "classify",
    };
    let Some(repr) = invalid_repr(hook, method).await? else {
        return Ok(());
    };
    let source_label = label.to_owned();
    let path = hook.value.clone();
    Err(match kind {
        PluginKind::Routing => PluginResolveError::NotRoutingPlugin {
            label: source_label,
            path,
            repr,
        },
        PluginKind::Classifier => PluginResolveError::NotClassifierPlugin {
            label: source_label,
            path,
            repr,
        },
    })
}
