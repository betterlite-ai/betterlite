use super::convert::{ConvertError, ModerationCallWire, NativeTextErrorPayload, TextCallWire};
use super::error::{CallFailure, NativeTextError, Raised, SessionError, class_error, raised};
use super::moderate::moderate;
use super::session::{Entry, TextSession};
use super::text::{TextAnswer, call as text_call, stream::Reader};
use betterlite_config::sections::deployment_request_params::collection_limits::{
    Layout, check_collections,
};
use pyo3::prelude::*;
use pyo3::types::{PyList, PyString};
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use serde::{Serialize, de::DeserializeOwned};
use std::sync::{Arc, Mutex, PoisonError};
use tokio_util::sync::CancellationToken;

mod tests;

type Blobs<'py> = Bound<'py, PyList>;
type Pending = PyResult<Py<PyAny>>;
type Chunk = PyResult<Option<String>>;

#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeTextSession {
    session: Arc<TextSession>,
}

#[pymethods]
impl NativeTextSession {
    #[new]
    fn new(settings: &str) -> PyResult<Self> {
        let session = TextSession::build(settings)?;
        Ok(Self {
            session: Arc::new(session),
        })
    }

    // the synchronous text completion, this thread waiting on the runtime with the GIL released
    fn text_completion(&self, py: Python<'_>, text: &str, _blobs: &Blobs<'_>) -> Pending {
        py.detach(|| {
            let call = text_wire(text)?;
            get_runtime().block_on(text_answer(&self.session, call))
        })
    }

    fn atext_completion(&self, py: Python<'_>, text: &str, _blobs: &Blobs<'_>) -> Pending {
        let call = text_wire(text)?;
        let session = Arc::clone(&self.session);
        future_into_py(py, async move { text_answer(&session, call).await }).map(Bound::unbind)
    }

    fn moderation(&self, py: Python<'_>, text: &str, _blobs: &Blobs<'_>) -> PyResult<String> {
        let call: ModerationCallWire = wire(text)?;
        let outcome =
            py.detach(|| get_runtime().block_on(moderate(&self.session, call, Entry::Sync)));
        encoded(outcome)
    }

    fn amoderation(&self, py: Python<'_>, text: &str, _blobs: &Blobs<'_>) -> Pending {
        let call: ModerationCallWire = wire(text)?;
        let session = Arc::clone(&self.session);
        future_into_py(py, async move {
            encoded(moderate(&session, call, Entry::Async).await)
        })
        .map(Bound::unbind)
    }
}

fn wire<T>(text: &str) -> PyResult<T>
where
    T: DeserializeOwned,
{
    serde_json::from_str(text)
        .map_err(|source| PyErr::from(SessionError::from(ConvertError::Json { source })))
}

// LiteLLM bounds none of these lists, so the envelope is counted before TextCallWire copies one
fn text_wire(text: &str) -> PyResult<TextCallWire> {
    if let Err(error) = check_collections(text.as_bytes(), Layout::Envelope) {
        let failure = raised(Raised::BadRequest, error.to_string(), None, None);
        return Err(class_error(&failure.0));
    }
    wire(text)
}

fn encoded<T>(outcome: Result<T, CallFailure>) -> PyResult<String>
where
    T: Serialize,
{
    match outcome {
        Ok(answer) => serde_json::to_string(&answer)
            .map_err(|source| PyErr::from(SessionError::from(ConvertError::Encode { source }))),
        Err(failure) => Err(class_error(&failure.0)),
    }
}

async fn text_answer(session: &TextSession, call: TextCallWire) -> Pending {
    let outcome = text_call(session, call).await;
    if let Ok(TextAnswer::Pending(pending)) = outcome {
        let (deployment, request) = *pending;
        let reader =
            Reader::new(session, &deployment, request).map_err(|error| class_error(&error.0))?;
        let handle = NativeTextStream {
            model: reader.model.clone(),
            provider: reader.provider.clone(),
            source: Arc::new(Mutex::new(Some(Box::new(reader)))),
            cancel: CancellationToken::new(),
        };
        return Python::attach(|py| Ok(Py::new(py, handle)?.into_any()));
    }
    let text = encoded(outcome)?;
    Python::attach(|py| Ok(PyString::new(py, &text).into_any().unbind()))
}

#[pyclass(frozen, module = "betterlite._native")]
pub(crate) struct NativeTextStream {
    #[pyo3(get)]
    model: String,
    #[pyo3(get)]
    provider: String,
    source: Source,
    cancel: CancellationToken,
}

type Source = Arc<Mutex<Option<Box<Reader>>>>;

async fn read(source: Source, cancel: CancellationToken) -> Chunk {
    let taken = source.lock().unwrap_or_else(PoisonError::into_inner).take();
    let Some(mut reader) = taken else {
        return Ok(None);
    };
    match cancel.run_until_cancelled(reader.next_text()).await {
        Some(Ok(Some(text))) => {
            let mut slot = source.lock().unwrap_or_else(PoisonError::into_inner);
            if !cancel.is_cancelled() {
                *slot = Some(reader);
            }
            Ok(Some(text))
        }
        Some(Err(error)) => Err(stream_error(*error)?),
        Some(Ok(None)) | None => Ok(None),
    }
}

pub(super) fn stream_error(error: NativeTextErrorPayload) -> PyResult<PyErr> {
    let payload = encoded(Ok(&error))?;
    let cause = NativeTextError::new_err(error.message);
    Python::attach(|py| cause.value(py).setattr("payload", payload))?;
    Ok(cause)
}

#[pymethods]
impl NativeTextStream {
    fn next_chunk(&self, py: Python<'_>) -> Chunk {
        let source = Arc::clone(&self.source);
        let cancel = self.cancel.clone();
        py.detach(move || get_runtime().block_on(read(source, cancel)))
    }

    fn anext_chunk(&self, py: Python<'_>) -> Pending {
        let source = Arc::clone(&self.source);
        let cancel = self.cancel.clone();
        future_into_py(py, read(source, cancel)).map(Bound::unbind)
    }

    fn close(&self) {
        self.cancel.cancel();
        *self.source.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn aclose(&self, py: Python<'_>) -> Pending {
        self.close();
        future_into_py(py, async { Ok(()) }).map(Bound::unbind)
    }
}
