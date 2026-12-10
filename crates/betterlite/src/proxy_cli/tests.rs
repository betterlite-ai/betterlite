#![cfg(test)]

mod doubles;
mod flags;
mod hooks;
mod launch;
mod order;
mod support;

use std::error::Error as _;
use std::fs;
use std::sync::Arc;

use betterlite_pyhost::json_values::{JsonObject, JsonValue};
use betterlite_server_management::python_hooks::slots::HookSlot;
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};

use crate::lifespan::{StartupHookError, StartupHooks};
use crate::startup_hooks_py::adapter::PyStartupHooks;

const STARTUP_MODULE: &str = "order = []\ndef first():\n    order.append('first')\nasync def second():\n    order.append('second')\ndef fail():\n    raise ValueError('startup failure')\ndef after():\n    order.append('after')\ndef recorded():\n    return order\n";

#[tokio::test]
async fn startup_adapter_preserves_specs_and_error_source() {
    let hooks = Arc::new(PythonHooks::new(None));
    let port: Arc<dyn StartupHooks> = Arc::new(PyStartupHooks {
        hooks: Arc::clone(&hooks),
    });
    port.run(&[]).await.unwrap();
    let error = port.run(&[" unmodified ".to_owned()]).await.unwrap_err();
    assert_eq!(error.to_string(), "worker startup hook failed");
    assert_eq!(
        error.source().unwrap().to_string(),
        "Invalid hook spec ' unmodified ': expected format is 'module.path:function_name'"
    );
    assert!(matches!(
        error,
        StartupHookError::Python {
            source: HooksError::StartupSpec { spec }
        } if spec == " unmodified "
    ));
    hooks.shutdown().await;
}

#[tokio::test]
async fn startup_adapter_uses_shared_interpreter_and_stops_on_failure() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("b8375_startup.py"), STARTUP_MODULE).unwrap();
    let hooks = Arc::new(PythonHooks::new(Some(directory.path().join("config.yaml"))));
    let recorded = hooks
        .load_hook(HookSlot::CustomAuth, "b8375_startup.recorded")
        .await
        .unwrap();
    let port: Arc<dyn StartupHooks> = Arc::new(PyStartupHooks {
        hooks: Arc::clone(&hooks),
    });
    port.run(&[
        "b8375_startup:first".to_owned(),
        "b8375_startup:second".to_owned(),
    ])
    .await
    .unwrap();
    let error = port
        .run(&[
            "b8375_startup:fail".to_owned(),
            "b8375_startup:after".to_owned(),
        ])
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        StartupHookError::Python {
            source: HooksError::Startup { spec, .. }
        } if spec == "b8375_startup:fail"
    ));
    assert_eq!(
        recorded.call(Vec::new(), JsonObject::new()).await.unwrap(),
        serde_json::from_str::<JsonValue>(r#"["first","second"]"#).unwrap()
    );
    hooks.shutdown().await;
}
