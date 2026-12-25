#![cfg(test)]

use std::error::Error as _;
use std::fs;
use std::sync::Arc;

use betterlite_server_management::python_hooks::{HooksError, PythonHooks};
use rstest::rstest;

use super::adapter::PyStartupHooks;
use crate::lifespan::{StartupHookError, StartupHooks};

#[tokio::test]
async fn dyn_port_preserves_failure() {
    let folder = tempfile::tempdir().unwrap();
    let config = folder.path().join("config.yaml");
    fs::write(&config, "model_list: []\n").unwrap();
    fs::write(folder.path().join("b8587_startup_failure.py"), "from pathlib import Path\nmarker = Path(__file__).with_suffix('.log')\nasync def first():\n    marker.write_text('first')\ndef fail():\n    marker.write_text(marker.read_text() + ',fail')\n    raise RuntimeError('startup broke')\ndef after():\n    marker.write_text('after')\n").unwrap();
    let hooks = Arc::new(PythonHooks::new(Some(config)));
    let port: Arc<dyn StartupHooks> = Arc::new(PyStartupHooks {
        hooks: Arc::clone(&hooks),
    });
    let specs = vec![
        "b8587_startup_failure:first".to_owned(),
        "b8587_startup_failure:fail".to_owned(),
        "b8587_startup_failure:after".to_owned(),
    ];
    let error = port.run(&specs).await.unwrap_err();
    assert_eq!(error.to_string(), "worker startup hook failed");
    let source = error
        .source()
        .unwrap()
        .downcast_ref::<HooksError>()
        .unwrap();
    assert!(
        matches!(source, HooksError::Startup { spec, message, .. } if spec == "b8587_startup_failure:fail" && message == "startup broke")
    );
    assert_eq!(
        fs::read_to_string(folder.path().join("b8587_startup_failure.log")).unwrap(),
        "first,fail"
    );
    hooks.shutdown().await;
}

#[rstest]
#[case::blank("")]
#[case::spaces("  ")]
#[case::invalid("module.function")]
#[tokio::test]
async fn specs_are_not_filtered(#[case] spec: &str) {
    let hooks = Arc::new(PythonHooks::new(None));
    let port: Arc<dyn StartupHooks> = Arc::new(PyStartupHooks { hooks });
    let error = port.run(&[spec.to_owned()]).await.unwrap_err();
    assert!(
        matches!(error, StartupHookError::Python { source: HooksError::StartupSpec { spec: actual } } if actual == spec)
    );
}

#[tokio::test]
async fn dyn_port_runs_success_list() {
    let folder = tempfile::tempdir().unwrap();
    let config = folder.path().join("config.yaml");
    fs::write(&config, "model_list: []\n").unwrap();
    fs::write(folder.path().join("b8587_startup_success.py"), "from pathlib import Path\nmarker = Path(__file__).with_suffix('.log')\ndef first():\n    marker.write_text('first')\nasync def second():\n    marker.write_text(marker.read_text() + ',second')\n").unwrap();
    let hooks = Arc::new(PythonHooks::new(Some(config)));
    let port: Arc<dyn StartupHooks> = Arc::new(PyStartupHooks {
        hooks: Arc::clone(&hooks),
    });
    port.run(&[]).await.unwrap();
    assert!(!folder.path().join("b8587_startup_success.log").exists());
    port.run(&[
        "b8587_startup_success:first".to_owned(),
        "b8587_startup_success:second".to_owned(),
    ])
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(folder.path().join("b8587_startup_success.log")).unwrap(),
        "first,second"
    );
    hooks.shutdown().await;
}
