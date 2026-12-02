use std::sync::{Arc, Mutex as StdMutex};

use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_completion::types::{RouterError, RouterStream, SyncChunkStream};
use betterlite_sdk::router_generic::messages_stream::MessagesStream;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use tokio::sync::{Mutex, watch};

use super::convert::encode;
use super::error::{convert_error, generic_error, router_error};

// The two stream shapes B6020 hands back: the wrapped async stream, or the sync fallback wrapper.
enum ChatSource {
    Async(Box<dyn RouterStream>),
    Sync(Box<dyn SyncChunkStream>),
}

impl ChatSource {
    fn hidden_params(&self) -> JsonObject {
        match self {
            Self::Async(stream) => stream.hidden_params(),
            Self::Sync(stream) => stream.hidden_params(),
        }
    }
}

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
    pub(crate) fn async_stream(stream: Box<dyn RouterStream>) -> Self {
        Self::new(ChatSource::Async(stream))
    }

    pub(crate) fn sync_stream(stream: Box<dyn SyncChunkStream>) -> Self {
        Self::new(ChatSource::Sync(stream))
    }

    fn new(source: ChatSource) -> Self {
        let hidden = source.hidden_params();
        Self {
            source: Arc::new(Mutex::new(Some(source))),
            hidden: Arc::new(StdMutex::new(hidden)),
            cancel: watch::channel(false).0,
        }
    }

    fn store_hidden(&self, value: JsonObject) {
        match self.hidden.lock() {
            Ok(mut current) => *current = value,
            Err(poisoned) => *poisoned.into_inner() = value,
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
        self.cancel.send_replace(true);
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
            let found = source.hidden_params();
            self.store_hidden(found);
        }
        let current = match self.hidden.lock() {
            Ok(current) => current.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        encode(&Json::Object(current)).map_err(convert_error)
    }
}

// The next chunk, or None once the stream is closed or cancelled; the current source's hidden params land in `hidden`.
async fn next_json(
    source: &Arc<Mutex<Option<ChatSource>>>,
    hidden: &Arc<StdMutex<JsonObject>>,
    cancel: &watch::Sender<bool>,
) -> Result<Option<Json>, RouterError> {
    let mut closed = cancel.subscribe();
    if *closed.borrow() {
        return Ok(None);
    }
    let mut guard = tokio::select! {
        guard = source.lock() => guard,
        _ = closed.changed() => return Ok(None),
    };
    let Some(stream) = guard.as_mut() else {
        return Ok(None);
    };
    let outcome = tokio::select! {
        outcome = next_of(stream) => outcome,
        _ = closed.changed() => {
            close_source(stream).await;
            *guard = None;
            return Ok(None);
        }
    };
    let found = stream.hidden_params();
    match hidden.lock() {
        Ok(mut current) => *current = found,
        Err(poisoned) => *poisoned.into_inner() = found,
    }
    outcome
}

fn chunk_text(outcome: Result<Option<Json>, RouterError>) -> PyResult<Option<String>> {
    match outcome.map_err(router_error)? {
        None => Ok(None),
        Some(chunk) => encode(&chunk).map(Some).map_err(convert_error),
    }
}

// The facts FallbackAwareAnthropicMessagesStream reports, refreshed after every chunk.
#[derive(Clone, Default)]
struct MessagesFacts {
    hidden: HiddenParams,
    adopted: bool,
    buffered: bool,
    chunks: Option<Vec<Json>>,
    messages: Option<Vec<Json>>,
    model: Option<String>,
}

fn facts_of(stream: &MessagesStream) -> MessagesFacts {
    MessagesFacts {
        hidden: stream.hidden_params.clone(),
        adopted: stream.fallback_headers_adopted,
        buffered: stream.source.has_buffered_provider_output(),
        chunks: stream.source.chunks(),
        messages: stream.source.messages(),
        model: stream.source.model(),
    }
}

// One Python anthropic_messages stream: the fallback-aware wrapper and the facts it last reported.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeRouterMessagesStream {
    stream: Arc<Mutex<Option<MessagesStream>>>,
    facts: Arc<StdMutex<MessagesFacts>>,
}

impl NativeRouterMessagesStream {
    pub(crate) fn new(stream: MessagesStream) -> Self {
        let facts = facts_of(&stream);
        Self {
            stream: Arc::new(Mutex::new(Some(stream))),
            facts: Arc::new(StdMutex::new(facts)),
        }
    }

    fn facts(&self) -> MessagesFacts {
        match self.facts.lock() {
            Ok(facts) => facts.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

#[pymethods]
impl NativeRouterMessagesStream {
    // the only form the messages call has: an awaitable chunk of raw bytes, or None at the end
    #[cfg_attr(test, mutants::skip)]
    fn anext_chunk<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = Arc::clone(&self.stream);
        let facts = Arc::clone(&self.facts);
        future_into_py(py, async move {
            let mut guard = stream.lock().await;
            let Some(messages) = guard.as_mut() else {
                return Ok::<_, PyErr>(None);
            };
            let outcome = messages.next_chunk().await;
            store_facts(&facts, messages);
            let chunk = outcome.map_err(generic_error)?;
            Python::attach(|attached| {
                Ok::<_, PyErr>(chunk.map(|bytes| PyBytes::new(attached, &bytes).unbind()))
            })
        })
    }

    #[cfg_attr(test, mutants::skip)]
    fn aclose<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = Arc::clone(&self.stream);
        future_into_py(py, async move {
            let taken = stream.lock().await.take();
            if let Some(mut messages) = taken {
                messages.close().await;
            }
            Ok::<(), PyErr>(())
        })
    }

    #[cfg_attr(test, mutants::skip)]
    fn hidden_params(&self) -> PyResult<String> {
        encode(&Json::Object(self.facts().hidden)).map_err(convert_error)
    }

    fn fallback_headers_adopted(&self) -> bool {
        self.facts().adopted
    }

    fn has_buffered_provider_output(&self) -> bool {
        self.facts().buffered
    }

    fn chunks_json(&self) -> PyResult<Option<String>> {
        chunks_text(self.facts().chunks)
    }

    fn messages_json(&self) -> PyResult<Option<String>> {
        chunks_text(self.facts().messages)
    }

    fn model(&self) -> Option<String> {
        self.facts().model
    }
}

fn store_facts(facts: &Arc<StdMutex<MessagesFacts>>, found: &MessagesStream) {
    let current = facts_of(found);
    match facts.lock() {
        Ok(mut stored) => *stored = current,
        Err(poisoned) => *poisoned.into_inner() = current,
    }
}

fn chunks_text(chunks: Option<Vec<Json>>) -> PyResult<Option<String>> {
    chunks
        .map(|items| encode(&Json::List(items)).map_err(convert_error))
        .transpose()
}
