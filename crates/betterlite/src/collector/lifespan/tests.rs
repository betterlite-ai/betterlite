#![cfg(test)]

use std::collections::BTreeMap;
use std::process;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_server::server::listener::ListenerOptions;
use betterlite_server_management::python_hooks::PythonHooks;
use tracing::Level;
use tracing::subscriber::set_default;

use super::LifespanCollector;
use crate::collector::{CollectorLifecycle as _, LifecycleError};
use crate::lifespan::LifespanInputs;
use crate::proxy_cli::deps::OutputBuffer;
use crate::proxy_cli::tests::doubles::{
    Recorder, RecordingServe, RecordingShutdown, RecordingStartup,
};

const CONFIG: &str = "general_settings:\n  master_key: sk-test\n";
const NO_MASTER_KEY: &str = "model_list: []\n";

fn collector(
    source: &str,
    environment: BTreeMap<String, String>,
    recorder: &Recorder,
) -> LifespanCollector {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    LifespanCollector {
        inputs: LifespanInputs {
            config,
            loaded_config_path: None,
            environment,
            host: "127.0.0.1".to_owned(),
            port: 4000,
            output: Box::new(OutputBuffer::default()),
            stderr: Box::new(OutputBuffer::default()),
            python_hooks: Arc::new(PythonHooks::new(None)),
            startup_hooks: None,
            semantic_filter: None,
            semantic_filter_router: None,
            stored_secret_counter: None,
            startup: Arc::new(RecordingStartup {
                recorder: recorder.clone(),
            }),
            shutdown: Arc::new(RecordingShutdown {
                recorder: recorder.clone(),
            }),
            serve: Arc::new(RecordingServe {
                recorder: recorder.clone(),
            }),
            listener: ListenerOptions::default(),
        },
        started: None,
    }
}

fn count(recorder: &Recorder, entry: &str) -> usize {
    recorder
        .entries()
        .iter()
        .filter(|item| item.as_str() == entry)
        .count()
}

fn shutdown_entries(recorder: &Recorder) -> Vec<String> {
    recorder
        .entries()
        .into_iter()
        .filter(|entry| entry.starts_with("shutdown ") || entry.as_str() == "flush_langfuse")
        .collect()
}

#[tokio::test]
async fn collector_startup_runs_the_startup_steps_once() {
    let recorder = Recorder::default();
    let mut lifecycle = collector(CONFIG, BTreeMap::new(), &recorder);
    lifecycle.startup().await.unwrap();
    assert_eq!(count(&recorder, "jwt_auth"), 1);
    assert_eq!(count(&recorder, "startup AdaptiveRouterFlusher"), 1);
    assert_eq!(count(&recorder, "model_info_refresh"), 1);
    assert!(shutdown_entries(&recorder).is_empty());
    assert!(
        !recorder
            .entries()
            .iter()
            .any(|entry| entry.starts_with("serve "))
    );
    assert!(lifecycle.started.is_some());
}

#[tokio::test]
async fn collector_shutdown_runs_the_shutdown_steps_with_what_startup_returned() {
    let logs = OutputBuffer::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(Level::TRACE)
        .without_time()
        .with_ansi(false)
        .finish();
    let _guard = set_default(subscriber);
    let directory = tempfile::tempdir().unwrap();
    let mut environment = BTreeMap::new();
    environment.insert(
        "PROMETHEUS_MULTIPROC_DIR".to_owned(),
        directory.path().to_str().unwrap().to_owned(),
    );
    let recorder = Recorder::default();
    let mut lifecycle = collector(CONFIG, environment, &recorder);
    let marked = format!("marked worker {} as dead", process::id());
    lifecycle.startup().await.unwrap();
    assert!(!logs.text().contains(&marked));
    lifecycle.shutdown().await.unwrap();
    let stopped = shutdown_entries(&recorder);
    assert_eq!(
        stopped.first().map(String::as_str),
        Some("shutdown PauseScheduledJobs")
    );
    assert_eq!(stopped.last().map(String::as_str), Some("flush_langfuse"));
    assert_eq!(count(&recorder, "shutdown CloseJwtHandler"), 1);
    assert!(logs.text().contains(&marked));
    assert_eq!(count(&recorder, "jwt_auth"), 1);
    assert!(lifecycle.started.is_none());
    lifecycle.shutdown().await.unwrap();
    assert_eq!(shutdown_entries(&recorder), stopped);
}

#[tokio::test]
async fn collector_shutdown_after_a_failed_startup_does_nothing() {
    let recorder = Recorder::default();
    let mut lifecycle = collector(NO_MASTER_KEY, BTreeMap::new(), &recorder);
    let error = lifecycle.startup().await.unwrap_err();
    assert!(matches!(error, LifecycleError::Startup { .. }));
    assert!(lifecycle.started.is_none());
    lifecycle.shutdown().await.unwrap();
    assert!(shutdown_entries(&recorder).is_empty());
}

#[tokio::test]
async fn collector_shutdown_without_a_startup_does_nothing() {
    let recorder = Recorder::default();
    let mut lifecycle = collector(CONFIG, BTreeMap::new(), &recorder);
    lifecycle.shutdown().await.unwrap();
    assert!(recorder.entries().is_empty());
}
