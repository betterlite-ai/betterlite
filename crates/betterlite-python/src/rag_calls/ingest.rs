use super::convert::{FileDataWire, IngestWire};
use super::error::{BuildFailure, class_error};
use betterlite_rag::rag_ingest_entry::entry::{IngestCall, aingest};
use betterlite_rag::rag_ingest_entry::registry::deps::RagIngestDeps;
use pyo3::PyErr;
use pyo3::exceptions::PyValueError;
// litellm.aingest with the wheel's ports: the file data decoded, the provider pipeline run, the answer as JSON.
#[cfg_attr(test, mutants::skip)]
pub(crate) async fn ingest(wire: IngestWire, deps: &RagIngestDeps) -> Result<String, PyErr> {
    let file_data = match wire.file_data {
        Some(data) => Some(
            FileDataWire::resolve(data)
                .map_err(|error| PyValueError::new_err(error.to_string()))?,
        ),
        None => None,
    };
    let call = IngestCall {
        options: wire.ingest_options,
        file_data,
        file: wire.file,
        file_url: wire.file_url,
        file_id: wire.file_id,
        router: None,
    };
    match aingest(call, deps).await {
        Ok(response) => serde_json::to_string(&response)
            .map_err(|source| PyErr::from(BuildFailure::Json(source))),
        Err(failure) => Err(class_error(&failure.class)),
    }
}
