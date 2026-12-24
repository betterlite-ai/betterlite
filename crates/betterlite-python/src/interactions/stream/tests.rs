#![cfg(test)]
use super::{Active, NativeInteractionsStream, Outcome, bridge_error, finish, native_class};
use crate::completion::setup::redactor;
use crate::interactions::{NativeInteractionsError, bridge::Failure};
use betterlite_core::api::interactions::create::error::operation::ClassScope;
use betterlite_core::api::interactions::streaming::error::InteractionStreamError;
use betterlite_core::api::interactions::utils::selection::InteractionsProvider;
use betterlite_core::api::responses_handler::error::InteractionsStreamError;
use betterlite_error::error::ErrorClass;
use betterlite_vertex::studio_interactions::config::error::GoogleInteractionError;
use futures_util::FutureExt as _;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::{Mutex, oneshot};
use tokio::task::yield_now;
use tokio_util::task::TaskTracker;
#[tokio::test]
async fn close_drains_tracker() {
    let tasks = TaskTracker::new();
    let response = serde_json::from_str(r#"{"id":"i1"}"#).unwrap();
    let active = Active {
        outcome: Outcome::Complete(response),
        credential: Some(SecretString::from("custom-prefix-42")),
    };
    let stream = NativeInteractionsStream {
        stream: Arc::new(Mutex::new(Some(Box::new(active)))),
        tasks: tasks.clone(),
        redactor: Arc::new(redactor().unwrap()),
    };
    let (release, signal) = oneshot::channel::<()>();
    let logged = tasks.spawn(async move {
        signal.await.unwrap();
    });
    let workers = TaskTracker::new();
    let closing = workers.spawn_blocking(move || {
        Python::initialize();
        Python::attach(|py| {
            stream.close(py);
            assert!(stream.tasks.is_empty());
            assert!(stream.stream.try_lock().unwrap().is_none());
            assert!(stream.next_chunk(py).unwrap().is_none());
        });
    });
    workers.close();
    while !tasks.is_closed() {
        assert!(!closing.is_finished());
        yield_now().await;
    }
    release.send(()).unwrap();
    closing.await.unwrap();
    logged.await.unwrap();
    workers.wait().await;
}

#[tokio::test]
async fn finish_waits_for_logging() {
    let tasks = TaskTracker::new();
    let (release, signal) = oneshot::channel::<()>();
    let logged = tasks.spawn(async move {
        signal.await.unwrap();
    });
    let stream = Mutex::new(None);
    let mut closing = Box::pin(finish(stream.lock().await, tasks.clone()));
    assert!(closing.as_mut().now_or_never().is_none());
    assert!(tasks.is_closed());
    release.send(()).unwrap();
    closing.await;
    assert!(tasks.is_empty());
    logged.await.unwrap();
}

#[rstest]
#[case::studio(InteractionsProvider::GoogleAiStudio, "gemini")]
#[case::vertex(InteractionsProvider::VertexAi, "vertex_ai")]
fn native_provider_failure(#[case] provider: InteractionsProvider, #[case] name: &str) {
    let error = InteractionStreamError::Transform {
        source: GoogleInteractionError::Status {
            status: 400,
            // An unstripped 403 in a provider message overrides the real HTTP status.
            message: "Invalid JSON payload received for custom-403.".to_owned(),
            headers: BTreeMap::new(),
        },
    };
    let credential = SecretString::from("custom-403");
    let class = native_class(
        &error,
        provider,
        "test-model",
        &redactor().unwrap(),
        Some(&credential),
    );
    assert_eq!(class.metadata().status_code, 400);
    assert_eq!(class.metadata().provider.as_deref(), Some(name));
    assert_eq!(class.metadata().model.as_deref(), Some("test-model"));
    assert!(matches!(class, ErrorClass::BadRequest(_)));
}

#[test]
fn bridge_preserves_bad_request() {
    Python::initialize();
    let upstream = Failure::Call(PyValueError::new_err(
        r#"{"type":"BadRequestError","message":"bad input for custom-prefix-42","status_code":400}"#,
    ));
    let scope = ClassScope {
        provider: "openai",
        model: "gpt-4o",
        credential: Some(&SecretString::from("custom-prefix-42")),
        redactor: &redactor().unwrap(),
    };
    let error = bridge_error(&InteractionsStreamError::Upstream(upstream), &scope);
    Python::attach(|py| {
        assert!(error.is_instance_of::<NativeInteractionsError>(py));
        let text = error.value(py).to_string();
        assert!(text.contains("BadRequestError"));
        assert!(text.contains("bad input for REDACTED"));
        assert!(!text.contains("custom-prefix-42"));
        assert!(text.contains("400"));
        assert!(text.contains("gpt-4o"));
        assert!(text.contains("openai"));
    });
}
