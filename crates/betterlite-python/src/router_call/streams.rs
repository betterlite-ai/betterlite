use std::pin::pin;
use std::sync::{Arc, Mutex as StdMutex};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_completion::types::{RouterError, RouterStream, SyncChunkStream};
use futures_util::future::{Either, select};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use tokio::sync::{Mutex, MutexGuard, watch};

use super::convert::{ConvertError, NativeErrorPayload};
use super::error::{convert_error, native};

// The two stream shapes B6020 hands back: the wrapped async stream, or the sync fallback wrapper.
pub(crate) enum ChatSource {
    Async(Box<dyn RouterStream>),
    Sync(Box<dyn SyncChunkStream>),
}

impl ChatSource {
    #[cfg_attr(test, mutants::skip)]
    fn hidden_params(&self) -> JsonObject {
        match self {
            Self::Async(stream) => stream.hidden_params(),
            Self::Sync(stream) => stream.hidden_params(),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
async fn next_of(source: &mut ChatSource) -> Result<Option<Json>, RouterError> {
    match source {
        ChatSource::Async(stream) => stream.next_chunk().await,
        ChatSource::Sync(stream) => match stream.next_chunk() {
            None => Ok(None),
            Some(Ok(chunk)) => Ok(Some(chunk)),
            Some(Err(error)) => Err(error),
        },
    }
}

#[cfg_attr(test, mutants::skip)]
async fn close_source(source: &mut ChatSource) {
    match source {
        ChatSource::Async(stream) => stream.close().await,
        ChatSource::Sync(stream) => stream.close(),
    }
}

// One Python chat stream: the current source, the hidden params it last reported, and the cancel signal.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeRouterChatStream {
    source: Arc<Mutex<Option<ChatSource>>>,
    hidden: Arc<StdMutex<JsonObject>>,
    cancel: watch::Sender<bool>,
}

impl NativeRouterChatStream {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn new(source: ChatSource) -> Self {
        let hidden = source.hidden_params();
        Self {
            source: Arc::new(Mutex::new(Some(source))),
            hidden: Arc::new(StdMutex::new(hidden)),
            cancel: watch::channel(false).0,
        }
    }
}

#[pymethods]
impl NativeRouterChatStream {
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

    // A close never waits on a read in progress: it signals, and the read closes the source it holds.
    #[cfg_attr(test, mutants::skip)]
    fn close(&self, py: Python<'_>) {
        let _previous = self.cancel.send_replace(true);
        let taken = match self.source.try_lock() {
            Ok(mut guard) => guard.take(),
            Err(_busy) => None,
        };
        if let Some(mut source) = taken {
            py.detach(move || {
                get_runtime().block_on(async move { close_source(&mut source).await });
            });
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn aclose<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.close(py);
        future_into_py(py, async { Ok::<(), PyErr>(()) })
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
            .map_err(|source| convert_error(ConvertError::Encode { source }))
    }
}

#[cfg_attr(test, mutants::skip)]
fn store_hidden(hidden: &StdMutex<JsonObject>, value: JsonObject) {
    match hidden.lock() {
        Ok(mut current) => *current = value,
        Err(poisoned) => *poisoned.into_inner() = value,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn lock_source<'source>(
    source: &'source Arc<Mutex<Option<ChatSource>>>,
    closed: &mut watch::Receiver<bool>,
) -> Option<MutexGuard<'source, Option<ChatSource>>> {
    if *closed.borrow() {
        return None;
    }
    let mut lock = pin!(source.lock());
    let mut changed = pin!(closed.changed());
    match select(lock.as_mut(), changed.as_mut()).await {
        Either::Left((guard, _changed)) => Some(guard),
        Either::Right((_changed, _lock)) => None,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn next_step(
    guard: &mut MutexGuard<'_, Option<ChatSource>>,
    closed: &mut watch::Receiver<bool>,
) -> Option<Result<Option<Json>, RouterError>> {
    let stream = guard.as_mut()?;
    let mut next = pin!(next_of(stream));
    let mut changed = pin!(closed.changed());
    match select(next.as_mut(), changed.as_mut()).await {
        Either::Left((outcome, _changed)) => Some(outcome),
        Either::Right((_changed, _next)) => None,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn next_json(
    source: &Arc<Mutex<Option<ChatSource>>>,
    hidden: &Arc<StdMutex<JsonObject>>,
    cancel: &watch::Sender<bool>,
) -> Result<Option<Json>, RouterError> {
    let mut closed = cancel.subscribe();
    let Some(mut guard) = lock_source(source, &mut closed).await else {
        return Ok(None);
    };
    let step = next_step(&mut guard, &mut closed).await;
    match step {
        Some(outcome) => {
            if let Some(stream) = guard.as_mut() {
                store_hidden(hidden, stream.hidden_params());
            }
            outcome
        }
        None => {
            if let Some(mut source) = guard.take() {
                close_source(&mut source).await;
            }
            Ok(None)
        }
    }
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
        .map_err(|source| convert_error(ConvertError::Encode { source }))
}
