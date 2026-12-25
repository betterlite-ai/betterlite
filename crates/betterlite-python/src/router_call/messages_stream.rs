use std::sync::{Arc, Mutex as StdMutex};

use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_sdk::router_call_contract::GenericStream as _;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_generic::messages_stream::MessagesStream;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use pyo3_async_runtimes::tokio::future_into_py;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::convert::{ConvertError, NativeErrorPayload};
use super::error::{convert_error, native};

mod tests;

#[derive(Clone, Default)]
struct MessagesFacts {
    hidden: HiddenParams,
    adopted: bool,
    buffered: bool,
    chunks: Option<Vec<Json>>,
    messages: Option<Vec<Json>>,
    model: Option<String>,
}

#[cfg_attr(test, mutants::skip)]
fn facts_of(stream: &MessagesStream) -> MessagesFacts {
    // The adapter swaps the source identity on fallback while the SDK wrapper retains the initial headers.
    let hidden = stream.source.hidden_params();
    MessagesFacts {
        adopted: stream.fallback_headers_adopted || hidden != stream.hidden_params,
        hidden,
        buffered: stream.source.has_buffered_provider_output(),
        chunks: stream.source.chunks(),
        messages: stream.source.messages(),
        model: stream.source.model(),
    }
}

#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeRouterMessagesStream {
    stream: Arc<Mutex<Option<MessagesStream>>>,
    facts: Arc<StdMutex<MessagesFacts>>,
    cancel: CancellationToken,
}

impl NativeRouterMessagesStream {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn new(stream: MessagesStream) -> Self {
        let facts = facts_of(&stream);
        Self {
            stream: Arc::new(Mutex::new(Some(stream))),
            facts: Arc::new(StdMutex::new(facts)),
            cancel: CancellationToken::new(),
        }
    }
}

#[pymethods]
impl NativeRouterMessagesStream {
    #[cfg_attr(test, mutants::skip)]
    fn anext_chunk<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = Arc::clone(&self.stream);
        let facts = Arc::clone(&self.facts);
        let cancel = self.cancel.clone();
        future_into_py(py, async move {
            let chunk = next_bytes(&stream, &facts, &cancel)
                .await
                .map_err(|error| native(NativeErrorPayload::from_generic_error(&error)))?;
            Python::attach(|attached| {
                Ok::<_, PyErr>(chunk.map(|bytes| PyBytes::new(attached, &bytes).unbind()))
            })
        })
    }

    #[cfg_attr(test, mutants::skip)]
    fn aclose<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = Arc::clone(&self.stream);
        let cancel = self.cancel.clone();
        future_into_py(py, async move {
            close_messages(&stream, &cancel).await;
            Ok::<(), PyErr>(())
        })
    }

    #[cfg_attr(test, mutants::skip)]
    fn hidden_params(&self) -> PyResult<String> {
        let facts = match self.facts.lock() {
            Ok(stored) => stored.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let hidden = facts.hidden;
        serde_json::to_string(&Json::Object(hidden))
            .map_err(|source| convert_error(ConvertError::Encode { source }))
    }

    #[cfg_attr(test, mutants::skip)]
    fn fallback_headers_adopted(&self) -> bool {
        match self.facts.lock() {
            Ok(facts) => facts.adopted,
            Err(poisoned) => poisoned.into_inner().adopted,
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn has_buffered_provider_output(&self) -> bool {
        match self.facts.lock() {
            Ok(facts) => facts.buffered,
            Err(poisoned) => poisoned.into_inner().buffered,
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn chunks_json(&self) -> PyResult<Option<String>> {
        let chunks = match self.facts.lock() {
            Ok(facts) => facts.chunks.clone(),
            Err(poisoned) => poisoned.into_inner().chunks.clone(),
        };
        chunks_text(chunks)
    }

    #[cfg_attr(test, mutants::skip)]
    fn messages_json(&self) -> PyResult<Option<String>> {
        let messages = match self.facts.lock() {
            Ok(facts) => facts.messages.clone(),
            Err(poisoned) => poisoned.into_inner().messages.clone(),
        };
        chunks_text(messages)
    }

    #[cfg_attr(test, mutants::skip)]
    fn model(&self) -> Option<String> {
        match self.facts.lock() {
            Ok(facts) => facts.model.clone(),
            Err(poisoned) => poisoned.into_inner().model.clone(),
        }
    }
}

async fn next_bytes(
    stream: &Mutex<Option<MessagesStream>>,
    facts: &StdMutex<MessagesFacts>,
    cancel: &CancellationToken,
) -> Result<Option<Vec<u8>>, GenericError> {
    let mut guard = stream.lock().await;
    let Some(messages) = guard.as_mut() else {
        return Ok(None);
    };
    let Some(outcome) = cancel.run_until_cancelled(messages.next_chunk()).await else {
        return Ok(None);
    };
    let current = facts_of(messages);
    match facts.lock() {
        Ok(mut stored) => *stored = current,
        Err(poisoned) => *poisoned.into_inner() = current,
    }
    outcome
}

async fn close_messages(stream: &Mutex<Option<MessagesStream>>, cancel: &CancellationToken) {
    cancel.cancel();
    let taken = stream.lock().await.take();
    if let Some(mut messages) = taken {
        messages.close().await;
    }
}

#[cfg_attr(test, mutants::skip)]
fn chunks_text(chunks: Option<Vec<Json>>) -> PyResult<Option<String>> {
    chunks
        .map(|items| {
            serde_json::to_string(&Json::List(items))
                .map_err(|source| convert_error(ConvertError::Encode { source }))
        })
        .transpose()
}
