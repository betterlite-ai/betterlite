use super::convert::{ConvertError, NativeErrorPayload};
use super::endpoints::provider::text_stream::caller_error;
use crate::completion::error::NativeError;
use betterlite_error::error::ErrorClass;
use betterlite_logging::payload::response::object_field;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::Redactor;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{RouterError, RouterStream, SyncChunkStream};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use serde::{Deserialize, Serialize};
use serde_with::rust::unwrap_or_skip;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
mod tests;
// The key of the frame a routed text stream sends right before its error, since the router keeps only the error's class.
pub(in crate::router_call) const TEXT_FAILURE: &str = "_router_text_failure";
// A fallback envelope's mapped cause and the provider's error body, which belongs to the cause when there is one.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::router_call) struct TextFailure {
    pub(in crate::router_call) cause: Option<ErrorClass>,
    // A null the provider sent stays a body, apart from one it never sent.
    #[serde(skip_serializing_if = "Option::is_none", with = "unwrap_or_skip")]
    pub(in crate::router_call) body: Option<Json>,
}
impl TextFailure {
    // The SDK's body for a status error: the answer's "error" member when it has one, null too, else the answer, and none when no bytes parsed.
    pub(in crate::router_call) fn answered(parsed: &[u8], sent: Json) -> Self {
        let error = object_field(&sent, "error").cloned();
        Self {
            cause: None,
            body: error.or_else(|| (!parsed.is_empty()).then_some(sent)),
        }
    }
}
// A chat SSE error body, scrubbed with the keys the SDK transport masks in a status body.
pub(crate) fn masked(mut sent: Json, redactor: &Redactor) -> Json {
    let keys = SensitiveDataMasker::with_patterns(["apikey", "sessiontoken"], ["cost"]);
    redact(&mut sent, &keys, redactor);
    sent
}
// A provider's error body keeps its shape: a sensitive key's value goes whole and every other text is redacted.
fn redact(value: &mut Json, keys: &SensitiveDataMasker, redactor: &Redactor) {
    match value {
        Json::Text(text) => *text = redactor.redact_string(text),
        Json::Object(fields) => {
            for (name, item) in fields {
                let normalized = name.to_lowercase().replace(['_', '-'], "");
                if keys.is_sensitive_key(name, &[]) || keys.sensitive_patterns.contains(&normalized)
                {
                    *item = Json::Text(REDACTED.to_owned());
                } else if let Json::Text(text) = item {
                    *text = redactor.redact_structured_value(Some(name.as_str()), text);
                } else {
                    redact(item, keys, redactor);
                }
            }
        }
        Json::List(items) => {
            for item in items {
                redact(item, keys, redactor);
            }
        }
        Json::Null | Json::Bool(_) | Json::Number(_) => {}
    }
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
// LiteLLM's openai mapping hands the provider's body to these four exceptions only.
fn with_body(error: &RouterError, body: Option<Json>) -> NativeErrorPayload {
    let mut payload = NativeErrorPayload::from_router_error(error);
    if body.is_some()
        && matches!(
            error.class,
            ErrorClass::BadRequest(_)
                | ErrorClass::RateLimit(_)
                | ErrorClass::InternalServer(_)
                | ErrorClass::ContentPolicyViolation(_)
        )
    {
        payload.body = body;
    }
    payload
}
fn stream_error(error: &RouterError, failure: TextFailure) -> Box<StreamError> {
    let TextFailure { cause, body } = failure;
    if error.original.is_none()
        && let ErrorClass::MidStreamFallback(details) = &error.class
    {
        return Box::new(StreamError {
            payload: NativeErrorPayload::from_router_error(error),
            original: cause.map(|class| with_body(&RouterError::from(class), body)),
            generated_content: Some(details.generated_content.clone()),
            is_pre_first_chunk: Some(details.is_pre_first_chunk),
        });
    }
    Box::new(StreamError {
        payload: with_body(error, body),
        original: None,
        generated_content: None,
        is_pre_first_chunk: None,
    })
}
// A routed text stream: chunks arrive as JSON text, and a failure frame comes right before its error.
pub(crate) struct TextSource(pub(crate) Box<dyn RouterStream>, pub(crate) Redactor);
impl TextSource {
    async fn next(&mut self) -> Result<Option<Json>, Box<StreamError>> {
        let raised = |error: RouterError| stream_error(&error, TextFailure::default());
        let frame = match self.0.next_chunk().await {
            Ok(Some(Json::Text(text))) => {
                let chunk = serde_json::from_str(&text).map_err(RouterError::from);
                return chunk.map(Some).map_err(raised);
            }
            Ok(Some(Json::Object(mut fields))) if fields.contains_key(TEXT_FAILURE) => {
                fields.shift_remove(TEXT_FAILURE)
            }
            Err(error) => return Err(self.mapped(error, TextFailure::default())),
            item @ Ok(_) => return item.map_err(raised),
        };
        let text = serde_json::to_string(&frame);
        let encoded = text.and_then(|sent| serde_json::from_str::<TextFailure>(&sent));
        let failure = encoded.map_err(|source| raised(RouterError::from(source)))?;
        let error = match self.0.next_chunk().await {
            Err(error) => error,
            Ok(_) => RouterError::from(String::from("a failure frame came without its error")),
        };
        Err(self.mapped(error, failure))
    }
    // The deployment saw the original iteration failure; the caller sees its exception mapping.
    fn mapped(&self, mut error: RouterError, failure: TextFailure) -> Box<StreamError> {
        error.class = caller_error(GenericError::from(error.class), &self.1).class();
        stream_error(&error, failure)
    }
}
// The stream shapes Python reads: B6020's wrapped async stream or sync fallback wrapper, and a routed text stream.
pub(crate) enum ChatSource {
    Async(Box<dyn RouterStream>),
    Sync(Box<dyn SyncChunkStream>),
    Text(Box<TextSource>),
}
impl ChatSource {
    #[cfg_attr(test, mutants::skip)]
    fn hidden_params(&self) -> JsonObject {
        match self {
            Self::Async(stream) => stream.hidden_params(),
            Self::Sync(stream) => stream.hidden_params(),
            Self::Text(stream) => stream.0.hidden_params(),
        }
    }
}
#[cfg_attr(test, mutants::skip)]
async fn next_of(source: &mut ChatSource) -> Result<Option<Json>, Box<StreamError>> {
    let raised = |error: RouterError| stream_error(&error, TextFailure::default());
    match source {
        ChatSource::Async(stream) => stream.next_chunk().await.map_err(raised),
        ChatSource::Sync(stream) => stream.next_chunk().transpose().map_err(raised),
        ChatSource::Text(stream) => stream.next().await,
    }
}
#[cfg_attr(test, mutants::skip)]
async fn close_source(source: &mut ChatSource) {
    match source {
        ChatSource::Async(stream) => stream.close().await,
        ChatSource::Sync(stream) => stream.close(),
        ChatSource::Text(stream) => stream.0.close().await,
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
) -> Result<Option<Json>, Box<StreamError>> {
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
fn chunk_text(outcome: Result<Option<Json>, Box<StreamError>>) -> PyResult<Option<String>> {
    let chunk = match outcome {
        Ok(None) => return Ok(None),
        Ok(Some(chunk)) => chunk,
        Err(error) => {
            let text = serde_json::to_string(&error)
                .map_err(|source| PyErr::from(ConvertError::Encode { source }))?;
            return Err(NativeError::new_err(text));
        }
    };
    serde_json::to_string(&chunk)
        .map(Some)
        .map_err(|source| PyErr::from(ConvertError::Encode { source }))
}
