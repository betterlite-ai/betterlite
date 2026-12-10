use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use betterlite_pyhost::json_values::{JsonObject, JsonValue};
use betterlite_server_management::python_hooks::slots::HookSlot;

use crate::job_scheduler::BoxFuture;
use crate::lifespan::LifespanInputs;
use crate::lifespan::error::LifespanError;
use crate::proxy_cli::deps::CliParts;
use crate::proxy_cli::deps::ports::LifespanRunner;

use super::doubles::{
    Recorder, RecordingProber, RecordingServe, RecordingShutdown, RecordingStartup,
};
use super::support::run;

struct HookLoadingRunner {
    recorder: Recorder,
    module: &'static str,
    expected: JsonValue,
    startup_spec: Option<&'static str>,
}

impl LifespanRunner for HookLoadingRunner {
    fn run(&self, inputs: LifespanInputs) -> BoxFuture<'_, Result<(), LifespanError>> {
        let hooks = Arc::clone(&inputs.python_hooks);
        let startup_hooks = inputs.startup_hooks.clone();
        let recorder = self.recorder.clone();
        let module = self.module;
        let expected = self.expected.clone();
        let startup_spec = self.startup_spec;
        Box::pin(async move {
            if let (Some(startup_hooks), Some(spec)) = (startup_hooks, startup_spec) {
                startup_hooks.run(&[spec.to_owned()]).await.unwrap();
            }
            let hook = hooks
                .load_hook(HookSlot::CustomAuth, &format!("{module}.recorded"))
                .await
                .unwrap();
            let answer = hook.call(Vec::new(), JsonObject::new()).await.unwrap();
            recorder.push(format!("hook matches={}", answer == expected));
            hooks.shutdown().await;
            Ok(())
        })
    }
}

fn hook_parts(recorder: &Recorder, runner: Arc<dyn LifespanRunner>) -> CliParts {
    let mut parts = CliParts::default();
    parts.prober = Some(Arc::new(RecordingProber {
        busy: false,
        recorder: recorder.clone(),
    }));
    parts.startup = Some(Arc::new(RecordingStartup {
        recorder: recorder.clone(),
    }));
    parts.shutdown = Some(Arc::new(RecordingShutdown {
        recorder: recorder.clone(),
    }));
    parts.serve = Some(Arc::new(RecordingServe {
        recorder: recorder.clone(),
    }));
    parts.lifespan = Some(runner);
    parts
}

fn write_config(directory: &Path) -> PathBuf {
    let path = directory.join("config.yaml");
    fs::write(&path, "general_settings:\n  master_key: sk-test\n").unwrap();
    path
}

fn write_module(directory: &Path, name: &str, body: &str) {
    fs::write(directory.join(format!("{name}.py")), body).unwrap();
}

fn marker_module(value: &str) -> String {
    format!("def recorded():\n    return [\"{value}\"]\n")
}

fn expected_value(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn last_entry(recorder: &Recorder) -> Option<String> {
    recorder.entries().pop()
}

#[test]
fn config_file_path_wins_over_the_config_flag() {
    let preferred = tempfile::tempdir().unwrap();
    let fallback = tempfile::tempdir().unwrap();
    write_module(
        preferred.path(),
        "b8375_preferred",
        &marker_module("preferred"),
    );
    write_module(
        fallback.path(),
        "b8375_preferred",
        &marker_module("fallback"),
    );
    let preferred_config = write_config(preferred.path());
    let fallback_config = write_config(fallback.path());
    let recorder = Recorder::default();
    let runner = Arc::new(HookLoadingRunner {
        recorder: recorder.clone(),
        module: "b8375_preferred",
        expected: expected_value("[\"preferred\"]"),
        startup_spec: None,
    });
    let outcome = run(
        &["--config", fallback_config.to_str().unwrap()],
        &[("CONFIG_FILE_PATH", preferred_config.to_str().unwrap())],
        &hook_parts(&recorder, runner),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert_eq!(last_entry(&recorder).as_deref(), Some("hook matches=true"));
}

#[test]
fn an_empty_config_file_path_falls_back_to_the_config_flag() {
    let directory = tempfile::tempdir().unwrap();
    write_module(
        directory.path(),
        "b8375_fallback",
        &marker_module("fallback"),
    );
    let config = write_config(directory.path());
    let recorder = Recorder::default();
    let runner = Arc::new(HookLoadingRunner {
        recorder: recorder.clone(),
        module: "b8375_fallback",
        expected: expected_value("[\"fallback\"]"),
        startup_spec: None,
    });
    let outcome = run(
        &["--config", config.to_str().unwrap()],
        &[("CONFIG_FILE_PATH", "")],
        &hook_parts(&recorder, runner),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert_eq!(last_entry(&recorder).as_deref(), Some("hook matches=true"));
}

#[test]
fn startup_hooks_share_the_python_hooks_arc() {
    let directory = tempfile::tempdir().unwrap();
    write_module(
        directory.path(),
        "b8375_shared",
        "order = []\ndef first():\n    order.append('first')\ndef recorded():\n    return order\n",
    );
    let config = write_config(directory.path());
    let recorder = Recorder::default();
    let runner = Arc::new(HookLoadingRunner {
        recorder: recorder.clone(),
        module: "b8375_shared",
        expected: expected_value("[\"first\"]"),
        startup_spec: Some("b8375_shared:first"),
    });
    let outcome = run(
        &["--config", config.to_str().unwrap()],
        &[],
        &hook_parts(&recorder, runner),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert_eq!(last_entry(&recorder).as_deref(), Some("hook matches=true"));
}
