use std::sync::{Arc, Mutex as StdMutex};

use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::chat_stream_fallback::ports::StreamFailure;
use betterlite_sdk::router_completion::types::{RouterError, RouterStream, SyncChunkStream};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use serde::Serialize;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::convert::{ConvertError, NativeErrorPayload};
use crate::completion::error::NativeError;

mod tests;

// A chat SSE error code that is not a string travels in the class's text code behind this tag.
pub(in crate::router_call) const SSE_JSON_CODE: &str = "\u{0}sse-json:";

// The class code of a chat SSE error body: a string as sent, any other JSON value tagged with its text.
pub(in crate::router_call) fn sse_code(code: Option<Json>) -> Option<String> {
    match code? {
        Json::Null => None,
        Json::Text(text) => Some(text),
        other @ (Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            let text = serde_json::to_string(&other).ok()?;
            Some(format!("{SSE_JSON_CODE}{text}"))
        }
    }
}

// The router keeps only the class, so a fallback envelope carries its cause in the body code its wire fields never read.
pub(in crate::router_call) fn carry_cause(caught: StreamFailure) -> ErrorClass {
    let mut class = caught.class;
    if let ErrorClass::MidStreamFallback(details) = &mut class {
        let cause = caught.original.as_ref();
        details.context.body_code = cause.and_then(|original| serde_json::to_string(original).ok());
    }
    class
}

// The native error a stream read raises: a fallback envelope adds its mapped cause and the stream state.
#[derive(Debug, Serialize)]
struct StreamError {
    #[serde(flatten)]
    payload: NativeErrorPayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    original: Option<NativeErrorPayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generated_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_pre_first_chunk: Option<bool>,
}

fn typed_payload(error: &RouterError) -> NativeErrorPayload {
    let mut payload = NativeErrorPayload::from_router_error(error);
    if let Some(Json::Object(fields)) = &mut payload.body
        && let Some(Json::Text(code)) = fields.get("code")
        && let Some(encoded) = code.strip_prefix(SSE_JSON_CODE)
        && let Ok(value) = serde_json::from_str::<Json>(encoded)
    {
        fields.insert(String::from("code"), value);
    }
    payload
}

fn stream_error(error: &RouterError) -> StreamError {
    let mut raised = StreamError {
        payload: typed_payload(error),
        original: None,
        generated_content: None,
        is_pre_first_chunk: None,
    };
    if error.original.is_none()
        && let ErrorClass::MidStreamFallback(details) = &error.class
    {
        let cause = details.context.body_code.as_deref();
        let original = cause.and_then(|text| serde_json::from_str::<ErrorClass>(text).ok());
        raised.original = original.map(|class| typed_payload(&RouterError::from(class)));
        raised.generated_content = Some(details.generated_content.clone());
        raised.is_pre_first_chunk = Some(details.is_pre_first_chunk);
    }
    raised
}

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
        ChatSource::Sync(stream) => stream.next_chunk().transpose(),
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
    store_hidden(hidden, stream.hidden_params());
    outcome
}

#[cfg_attr(test, mutants::skip)]
fn chunk_text(outcome: Result<Option<Json>, RouterError>) -> PyResult<Option<String>> {
    let chunk = match outcome {
        Ok(None) => return Ok(None),
        Ok(Some(chunk)) => chunk,
        Err(error) => {
            let text = serde_json::to_string(&stream_error(&error))
                .map_err(|source| PyErr::from(ConvertError::Encode { source }))?;
            return Err(NativeError::new_err(text));
        }
    };
    serde_json::to_string(&chunk)
        .map(Some)
        .map_err(|source| PyErr::from(ConvertError::Encode { source }))
}
