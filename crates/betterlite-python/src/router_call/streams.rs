use std::sync::{Arc, Mutex as StdMutex};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_completion::types::{RouterError, RouterStream, SyncChunkStream};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::convert::{ConvertError, NativeErrorPayload};
use super::error::native;

mod tests;

pub(super) const FINISH_USAGE: &str = "_router_text_finish_usage";

pub(crate) enum ChatSource {
    Async(Box<dyn RouterStream>),
    Sync(Box<dyn SyncChunkStream>),
    Finished { route: JsonObject, usage: Json },
}

impl ChatSource {
    #[cfg_attr(test, mutants::skip)]
    fn hidden_params(&self) -> JsonObject {
        match self {
            Self::Async(stream) => stream.hidden_params(),
            Self::Sync(stream) => stream.hidden_params(),
            Self::Finished { route, .. } => route.clone(),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
async fn next_of(source: &mut ChatSource) -> Result<Option<Json>, RouterError> {
    match source {
        ChatSource::Async(stream) => stream.next_chunk().await,
        ChatSource::Sync(stream) => stream.next_chunk().transpose(),
        ChatSource::Finished { .. } => Ok(None),
    }
}

#[cfg_attr(test, mutants::skip)]
async fn close_source(source: &mut ChatSource) {
    match source {
        ChatSource::Async(stream) => stream.close().await,
        ChatSource::Sync(stream) => stream.close(),
        ChatSource::Finished { .. } => {}
    }
}

// One Python chat stream: the current source, the hidden params it last reported, and the cancel signal.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeRouterChatStream {
    source: Arc<Mutex<Option<ChatSource>>>,
    hidden: Arc<StdMutex<JsonObject>>,
    cancel: CancellationToken,
}

impl From<ChatSource> for NativeRouterChatStream {
    #[cfg_attr(test, mutants::skip)]
    fn from(source: ChatSource) -> Self {
        let hidden = source.hidden_params();
        Self {
            source: Arc::new(Mutex::new(Some(source))),
            hidden: Arc::new(StdMutex::new(hidden)),
            cancel: CancellationToken::new(),
        }
    }
}

#[pymethods]
impl NativeRouterChatStream {
    fn finish_usage(&self) -> PyResult<Option<String>> {
        if let Ok(guard) = self.source.try_lock()
            && let Some(ChatSource::Finished { usage, .. }) = guard.as_ref()
        {
            return chunk_text(Ok(Some(usage.clone())));
        }
        Ok(None)
    }

    // the blocking form: waits for the source with the GIL released, and a close unblocks it
    #[cfg_attr(test, mutants::skip)]
    fn next_chunk(&self, py: Python<'_>) -> PyResult<Option<String>> {
        let source = Arc::clone(&self.source);
        let hidden = Arc::clone(&self.hidden);
        let cancel = self.cancel.clone();
        let outcome = py.detach(move || {
            get_runtime().block_on(async move { next_json(&source, &hidden, &cancel).await })
        });
        chunk_text(outcome)
    }

    #[cfg_attr(test, mutants::skip)]
    fn anext_chunk<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let source = Arc::clone(&self.source);
        let hidden = Arc::clone(&self.hidden);
        let cancel = self.cancel.clone();
        future_into_py(py, async move {
            let outcome = next_json(&source, &hidden, &cancel).await;
            Python::attach(|_attached| chunk_text(outcome))
        })
    }

    #[cfg_attr(test, mutants::skip)]
    fn close(&self, py: Python<'_>) {
        let source = Arc::clone(&self.source);
        let cancel = self.cancel.clone();
        py.detach(move || {
            get_runtime().block_on(close_chat(&source, &cancel));
        });
    }

    #[cfg_attr(test, mutants::skip)]
    fn aclose<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let source = Arc::clone(&self.source);
        let cancel = self.cancel.clone();
        future_into_py(py, async move {
            close_chat(&source, &cancel).await;
            Ok::<(), PyErr>(())
        })
    }

    // the current hidden params, read from the live source whenever no read holds it
    #[cfg_attr(test, mutants::skip)]
    fn hidden_params(&self) -> PyResult<String> {
        if let Ok(guard) = self.source.try_lock()
            && let Some(source) = guard.as_ref()
        {
            store_hidden(&self.hidden, source.hidden_params());
        }
        let current = match self.hidden.lock() {
            Ok(current) => current.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        serde_json::to_string(&Json::Object(current))
            .map_err(|source| PyErr::from(ConvertError::Encode { source }))
    }
}

#[cfg_attr(test, mutants::skip)]
fn store_hidden(hidden: &StdMutex<JsonObject>, value: JsonObject) {
    match hidden.lock() {
        Ok(mut current) => *current = value,
        Err(poisoned) => *poisoned.into_inner() = value,
    }
}

async fn close_chat(source: &Mutex<Option<ChatSource>>, cancel: &CancellationToken) {
    cancel.cancel();
    let taken = source.lock().await.take();
    if let Some(mut stream) = taken {
        close_source(&mut stream).await;
    }
}

async fn next_json(
    source: &Mutex<Option<ChatSource>>,
    hidden: &StdMutex<JsonObject>,
    cancel: &CancellationToken,
) -> Result<Option<Json>, RouterError> {
    let mut guard = source.lock().await;
    let Some(stream) = guard.as_mut() else {
        return Ok(None);
    };
    let Some(outcome) = cancel.run_until_cancelled(next_of(stream)).await else {
        return Ok(None);
    };
    let route = stream.hidden_params();
    if route.contains_key("_router_text_stream_options")
        && let Ok(Some(Json::Object(item))) = &outcome
        && let Some(usage) = item.get(FINISH_USAGE)
    {
        // Consume EOF for the deployment callback before publishing the finish update.
        let Some(end) = cancel.run_until_cancelled(next_of(stream)).await else {
            return Ok(None);
        };
        let terminal = end?;
        *stream = ChatSource::Finished {
            route,
            usage: usage.clone(),
        };
        return Ok(terminal);
    }
    store_hidden(hidden, route);
    outcome
}

#[cfg_attr(test, mutants::skip)]
fn chunk_text(outcome: Result<Option<Json>, RouterError>) -> PyResult<Option<String>> {
    let chunk = match outcome {
        Ok(None) => return Ok(None),
        Ok(Some(chunk)) => chunk,
        Err(error) => {
            return Err(native(NativeErrorPayload::from_router_error(&error)));
        }
    };
    serde_json::to_string(&chunk)
        .map(Some)
        .map_err(|source| PyErr::from(ConvertError::Encode { source }))
}
