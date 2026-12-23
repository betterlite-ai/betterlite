#![cfg(test)]
use super::{NativeInteractionsStream, Outcome, finish, native_class};
use crate::completion::setup::redactor;
use betterlite_core::api::interactions::streaming::error::InteractionStreamError;
use betterlite_core::api::interactions::utils::selection::InteractionsProvider;
use betterlite_error::error::ErrorClass;
use betterlite_vertex::studio_interactions::config::error::GoogleInteractionError;
use futures_util::FutureExt as _;
use pyo3::prelude::*;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::{Mutex, oneshot};
use tokio_util::task::TaskTracker;
#[test]
fn close_drains_tracker() {
    let tasks = TaskTracker::new();
    let response = serde_json::from_str(r#"{"id":"i1"}"#).unwrap();
    let stream = NativeInteractionsStream {
        stream: Arc::new(Mutex::new(Some(Box::new(Outcome::Complete(response))))),
        tasks: tasks.clone(),
        redactor: Arc::new(redactor().unwrap()),
    };
    Python::initialize();
    Python::attach(|py| {
        stream.close(py);
        assert!(tasks.is_closed());
        assert!(stream.stream.try_lock().unwrap().is_none());
        assert!(stream.next_chunk(py).unwrap().is_none());
    });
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

#[test]
fn native_provider_failure() {
    let error = InteractionStreamError::Transform {
        source: GoogleInteractionError::Status {
            status: 400,
            message: "Invalid JSON payload received.".to_owned(),
            headers: BTreeMap::new(),
        },
    };
    for (provider, name) in [
        (InteractionsProvider::GoogleAiStudio, "gemini"),
        (InteractionsProvider::VertexAi, "vertex_ai"),
    ] {
        let class = native_class(&error, provider, "test-model", &redactor().unwrap());
        assert_eq!(class.metadata().status_code, 400);
        assert_eq!(class.metadata().provider.as_deref(), Some(name));
        assert_eq!(class.metadata().model.as_deref(), Some("test-model"));
        assert!(matches!(class, ErrorClass::BadRequest(_)));
    }
}
