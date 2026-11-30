use super::convert::{Entry, IngestWire, QueryAnswerWire, QueryWire, SessionWire};
use super::deps;
use super::error::BuildFailure;
use super::ingest;
use super::query::QuerySession;
use betterlite_rag::rag_ingest_entry::registry::deps::RagIngestDeps;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::PyList;
use pyo3_async_runtimes::tokio::{future_into_py, get_runtime};
use std::sync::Arc;
const QUERY_ENTRY: &str = "this session serves the query entry";
const INGEST_ENTRY: &str = "this session serves the ingest entry";
// litellm.aingest and litellm.aquery: one session per entry, owning the ports and sub-sessions it needs.
#[pyclass(module = "betterlite._native")]
pub(crate) struct NativeRagSession {
    state: Arc<SessionState>,
}
enum SessionState {
    Ingestion(Box<RagIngestDeps>),
    Query(QuerySession),
}
#[cfg_attr(test, mutants::skip)]
#[pymethods]
impl NativeRagSession {
    #[new]
    #[cfg_attr(test, mutants::skip)]
    fn new(settings: &str) -> PyResult<Self> {
        let session: SessionWire = parse_request(settings)?;
        let state = match session.entry {
            Entry::Ingest => SessionState::Ingestion(Box::new(deps::build(&session)?)),
            Entry::Query => SessionState::Query(QuerySession::build(&session)?),
        };
        Ok(Self {
            state: Arc::new(state),
        })
    }
    // the synchronous ingest: one call on the runtime, this thread waiting with the GIL released
    #[cfg_attr(test, mutants::skip)]
    fn ingest(
        &self,
        py: Python<'_>,
        request: &str,
        _blobs: &Bound<'_, PyList>,
    ) -> PyResult<String> {
        let wire: IngestWire = parse_request(request)?;
        let state = Arc::clone(&self.state);
        py.detach(move || {
            get_runtime().block_on(async move {
                match state.as_ref() {
                    SessionState::Ingestion(deps) => ingest::ingest(wire, deps.as_ref()).await,
                    SessionState::Query(_) => Err(PyRuntimeError::new_err(QUERY_ENTRY)),
                }
            })
        })
    }
    // the awaitable ingest: the same call on the asyncio loop's runtime, handed back as a coroutine
    #[cfg_attr(test, mutants::skip)]
    fn aingest<'py>(
        &self,
        py: Python<'py>,
        request: &str,
        _blobs: &Bound<'py, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let wire: IngestWire = parse_request(request)?;
        let state = Arc::clone(&self.state);
        future_into_py(py, async move {
            match state.as_ref() {
                SessionState::Ingestion(deps) => ingest::ingest(wire, deps.as_ref()).await,
                SessionState::Query(_) => Err(PyRuntimeError::new_err(QUERY_ENTRY)),
            }
        })
    }
    // the synchronous query: search, rerank, complete and the settled answer as JSON text
    #[cfg_attr(test, mutants::skip)]
    fn query(&self, py: Python<'_>, request: &str, _blobs: &Bound<'_, PyList>) -> PyResult<String> {
        let wire: QueryWire = parse_request(request)?;
        let state = Arc::clone(&self.state);
        py.detach(move || {
            get_runtime().block_on(async move {
                match state.as_ref() {
                    SessionState::Query(session) => encode_answer(session.run(wire).await?),
                    SessionState::Ingestion(_) => Err(PyRuntimeError::new_err(INGEST_ENTRY)),
                }
            })
        })
    }
    // the awaitable query: the same pipeline on the asyncio loop's runtime
    #[cfg_attr(test, mutants::skip)]
    fn aquery<'py>(
        &self,
        py: Python<'py>,
        request: &str,
        _blobs: &Bound<'py, PyList>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let wire: QueryWire = parse_request(request)?;
        let state = Arc::clone(&self.state);
        future_into_py(py, async move {
            match state.as_ref() {
                SessionState::Query(session) => encode_answer(session.run(wire).await?),
                SessionState::Ingestion(_) => Err(PyRuntimeError::new_err(INGEST_ENTRY)),
            }
        })
    }
}
// both entry points answer the same JSON text or raise the class the failure picked
#[cfg_attr(test, mutants::skip)]
fn encode_answer(answer: QueryAnswerWire) -> PyResult<String> {
    serde_json::to_string(&answer).map_err(|source| PyErr::from(BuildFailure::Json(source)))
}
#[cfg_attr(test, mutants::skip)]
fn parse_request<T>(request: &str) -> PyResult<T>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_str(request).map_err(|source| PyErr::from(BuildFailure::Json(source)))
}
