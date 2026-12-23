mod tests;
use super::bridge::Responses;
use super::{invalid, provider};
use betterlite_core::api::interactions::create::{AsyncAnswer, CreateAnswer};
use betterlite_core::api::interactions::utils::selection::InteractionConfigs;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_vertex::studio_interactions::config::GoogleInteractionsConfig;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::task::TaskTracker;

type Outcome = AsyncAnswer<InteractionConfigs<GoogleInteractionsConfig>, Responses>;
#[pyclass(module = "betterlite._native")]
pub(super) struct NativeInteractionsStream {
    stream: Shared,
    tasks: TaskTracker,
}
#[cfg_attr(test, mutants::skip)]
pub(super) fn answer(outcome: Outcome, tasks: TaskTracker) -> PyResult<Py<PyAny>> {
    Python::attach(|py| {
        if let CreateAnswer::Complete(response) = outcome {
            let text = serde_json::to_string(&response).map_err(invalid)?;
            return Ok(("response", text).into_pyobject(py)?.into_any().unbind());
        }
        let stream = Arc::new(Mutex::new(Some(Box::new(outcome))));
        let handle = Py::new(py, NativeInteractionsStream { stream, tasks })?;
        Ok(("stream", handle).into_pyobject(py)?.into_any().unbind())
    })
}
#[pymethods]
impl NativeInteractionsStream {
    #[cfg_attr(test, mutants::skip)]
    fn next_chunk(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let shared = Arc::clone(&self.stream);
        let tasks = self.tasks.clone();
        py.detach(move || get_runtime().block_on(pull(shared, tasks)))
    }
    #[cfg_attr(test, mutants::skip)]
    fn anext_chunk<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let shared = Arc::clone(&self.stream);
        let tasks = self.tasks.clone();
        future_into_py(py, pull(shared, tasks))
    }
    fn close(&self, py: Python<'_>) {
        let shared = Arc::clone(&self.stream);
        let tasks = self.tasks.clone();
        py.detach(move || get_runtime().block_on(finish(shared, tasks)));
    }
    #[cfg_attr(test, mutants::skip)]
    fn aclose<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let future = finish(Arc::clone(&self.stream), self.tasks.clone());
        future_into_py(py, async move {
            future.await;
            Ok(())
        })
    }
}
type Shared = Arc<Mutex<Option<Box<Outcome>>>>;
async fn finish(stream: Shared, tasks: TaskTracker) {
    *stream.lock().await = None;
    tasks.close();
    tasks.wait().await;
}
#[cfg_attr(test, mutants::skip)]
async fn pull(stream: Shared, tasks: TaskTracker) -> PyResult<Option<String>> {
    let mut guard = stream.lock().await;
    let item = match guard.as_deref_mut() {
        Some(CreateAnswer::Native(source)) => source
            .next_chunk()
            .await
            .transpose()
            .map_err(|error| provider(&plain_error(&error.to_string()))),
        Some(CreateAnswer::Bridge(source)) => source
            .next_event()
            .await
            .transpose()
            .map_err(|error| provider(&plain_error(&error.to_string()))),
        Some(CreateAnswer::Complete(_)) | None => return Ok(None),
    };
    if let Ok(Some(event)) = item {
        return serde_json::to_string(&event).map(Some).map_err(invalid);
    }
    *guard = None;
    drop(guard);
    tasks.close();
    tasks.wait().await;
    item.map(|_| None)
}
