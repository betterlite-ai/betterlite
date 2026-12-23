#![cfg(test)]
use super::{NativeInteractionsStream, Outcome};
use pyo3::prelude::*;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::task::TaskTracker;
#[test]
fn close_drains_tracker() {
    let tasks = TaskTracker::new();
    let response = serde_json::from_str(r#"{"id":"i1"}"#).unwrap();
    let stream = NativeInteractionsStream {
        stream: Arc::new(Mutex::new(Some(Box::new(Outcome::Complete(response))))),
        tasks: tasks.clone(),
    };
    Python::initialize();
    Python::attach(|py| {
        stream.close(py);
        assert!(tasks.is_closed());
        assert!(stream.stream.try_lock().unwrap().is_none());
        assert!(stream.next_chunk(py).unwrap().is_none());
    });
}
