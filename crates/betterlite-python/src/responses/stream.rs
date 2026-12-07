mod events;

use std::sync::Arc;

use betterlite_core::api::response_synthetic_events::builder::build_unstamped_events;
use betterlite_core::api::responses_create_http::service::{
    CreateLive, CreateSynthetic, StreamSetup,
};
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, PrefetchedSource};
use betterlite_core::api::responses_stream_driver::synthetic::CHUNK_SIZE;
use betterlite_models::catalog::ModelCatalog;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use pyo3::prelude::*;
use pyo3::types::PyString;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use tokio::sync::Mutex;

use self::events::StreamState;
use super::convert::{ErrorPayload, affinity};
use super::error::{Failure, stream_error};

// One Responses stream, handed out as the event JSON Python iterates.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeResponsesStream {
    stream: Arc<Mutex<Option<StreamState>>>,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn live_stream(
    live: Box<CreateLive>,
    catalog: &ModelCatalog,
) -> Result<NativeResponsesStream, Failure> {
    let CreateLive { setup, source } = *live;
    build_stream(setup, source, catalog)
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn synthetic_stream(
    synthetic: Box<CreateSynthetic>,
    catalog: &ModelCatalog,
) -> Result<NativeResponsesStream, Failure> {
    let CreateSynthetic {
        setup,
        mut response,
    } = *synthetic;
    let events = build_unstamped_events(&mut response, CHUNK_SIZE)?;
    let mut items = Vec::with_capacity(events.len());
    for event in events {
        items.push(Ok(
            serde_json::to_vec(&event).map_err(|source| Failure::Encode { source })?
        ));
    }
    build_stream(setup, Box::new(PrefetchedSource::new(items)), catalog)
}

#[cfg_attr(test, mutants::skip)]
fn build_stream(
    setup: StreamSetup,
    source: Box<dyn PayloadSource>,
    catalog: &ModelCatalog,
) -> Result<NativeResponsesStream, Failure> {
    let metadata = affinity(setup.litellm_metadata.as_ref())?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(Failure::Redaction)?;
    let state = StreamState::new(setup, source, metadata, redactor, catalog);
    Ok(NativeResponsesStream {
        stream: Arc::new(Mutex::new(Some(state))),
    })
}

#[pymethods]
impl NativeResponsesStream {
    // the blocking form, waiting on the lock with the GIL released
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn next_chunk(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let stream = Arc::clone(&self.stream);
        let answer = py.detach(move || get_runtime().block_on(async move { next(&stream).await }));
        answer.map_err(|payload| stream_error(&payload))
    }

    // the awaitable form, needing a Python event loop a Rust test has none of
    #[cfg_attr(test, mutants::skip)]
    fn anext_chunk<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = Arc::clone(&self.stream);
        future_into_py(py, async move {
            let chunk = next(&stream)
                .await
                .map_err(|payload| stream_error(&payload))?;
            Python::attach(|attached| {
                Ok::<Option<Py<PyString>>, PyErr>(
                    chunk.map(|text| PyString::new(attached, &text).unbind()),
                )
            })
        })
    }

    // close after the end does nothing and does not raise
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn close(&self, py: Python<'_>) {
        let stream = Arc::clone(&self.stream);
        let closing = async move { *stream.lock().await = None };
        py.detach(move || get_runtime().block_on(closing));
    }

    #[cfg_attr(test, mutants::skip)]
    fn aclose<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = Arc::clone(&self.stream);
        future_into_py(py, async move {
            *stream.lock().await = None;
            Ok::<(), PyErr>(())
        })
    }
}

#[cfg_attr(test, mutants::skip)]
async fn next(stream: &Arc<Mutex<Option<StreamState>>>) -> Result<Option<String>, ErrorPayload> {
    let mut guard = stream.lock().await;
    match guard.as_mut() {
        Some(state) => state.next_event().await,
        None => Ok(None),
    }
}
