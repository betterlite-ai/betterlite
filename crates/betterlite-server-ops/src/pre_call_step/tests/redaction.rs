use std::fs::{File, read_to_string};
use std::sync::Arc;

use betterlite_redact::secret::Redactor;
use tracing::subscriber::set_default;

use super::support::Fake;
use super::{PreCallStep, TestKey, behavior, input_for, parts, step_for};
use betterlite_server_management::pre_call::route_type::RouteType;

const KEY: &str = "sk-abcdefghijklmnopqrstuvwxyz";

async fn debug_log(step: &PreCallStep<TestKey>, fixture: &str) -> String {
    let request = parts("/chat/completions", None);
    let key = TestKey::default();
    let input = input_for(fixture, &request, &key, RouteType::Completion);
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(Arc::new(File::create(&path).unwrap()))
        .finish();
    let guard = set_default(subscriber);
    step.run(input.data.clone(), &input, None).await.unwrap();
    drop(guard);
    read_to_string(&path).unwrap()
}

#[tokio::test]
async fn step_redacts_the_logged_body() {
    let fake = Arc::new(Fake::new(behavior()));
    let step = step_for(&fake);
    let fixture = format!(r#"{{"model": "gpt", "api_key": "{KEY}"}}"#);
    let written = debug_log(&step, &fixture).await;
    assert!(written.contains("receiving data"));
    assert!(written.contains("REDACTED"));
    assert!(!written.contains(KEY));
}

#[tokio::test]
async fn step_logs_through_the_redactor_it_is_given() {
    let fake = Arc::new(Fake::new(behavior()));
    let mut step = step_for(&fake);
    step.redactor = Arc::new(Redactor::new(64).unwrap());
    let fixture = format!(r#"{{"model": "gpt", "user": "{KEY}"}}"#);
    let written = debug_log(&step, &fixture).await;
    let received = written
        .lines()
        .find(|line| line.contains("receiving data"))
        .unwrap();
    assert!(received.contains(KEY));
}
