use std::sync::Arc;

use betterlite_config::rag::document::RAGIngestResponse;
use betterlite_core::rag::ingestion::config::IngestionOptions;
use betterlite_core::rag::ingestion::ocr::OcrOperation;
use betterlite_core::rag::ingestion::upload::{DEFAULT_CONTENT_TYPE, FileData};
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_openai::api::speech_chat_bridge::audio_base64::{
    SpeechAudioError, decode_chat_audio_base64,
};
use betterlite_redact::secret::Redactor;
use serde::Deserialize;

use crate::rag_ingest_entry::IngestError;
use crate::rag_ingest_entry::pipeline::run_ingest;
use crate::rag_ingest_entry::registry::build::{build_ingestion, raw_provider};
use crate::rag_ingest_entry::registry::deps::RagIngestDeps;

// litellm.ingest's file argument: {filename, content (base64), content_type}, every key optional
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileObject {
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
}

// One ingest request, grouped so aingest keeps the argument count the lint budget allows
pub struct IngestCall {
    pub options: IngestionOptions,
    pub file_data: Option<FileData>,
    pub file: Option<FileObject>,
    pub file_url: Option<String>,
    pub file_id: Option<String>,
    pub router: Option<Arc<dyn OcrOperation>>,
}

// What aingest raises, with the litellm exception class exception_type picked for it
#[derive(Debug)]
pub struct RaisedIngestError {
    pub error: IngestError,
    pub class: ErrorClass,
}

// litellm.ingest converts a file object into file_data only when no file_data was given, and an
// absent key takes its default while an empty one is used as given
#[must_use]
pub fn resolve_file_data(
    file_data: Option<FileData>,
    file: Option<FileObject>,
) -> Result<Option<FileData>, SpeechAudioError> {
    if file_data.is_some() {
        return Ok(file_data);
    }
    let Some(file) = file else {
        return Ok(None);
    };
    let content = file.content.unwrap_or_default();
    Ok(Some(FileData {
        filename: file.filename.unwrap_or_else(|| "document".to_owned()),
        content: decode_chat_audio_base64(&content)?,
        content_type: file
            .content_type
            .unwrap_or_else(|| DEFAULT_CONTENT_TYPE.to_owned()),
    }))
}

// litellm.aingest: read the provider, convert the file, build the provider's ingestion, run it, and
// hand every failure to exception_type under the raw custom_llm_provider
pub async fn aingest(
    call: IngestCall,
    deps: &RagIngestDeps,
) -> Result<RAGIngestResponse, RaisedIngestError> {
    let IngestCall {
        options,
        file_data,
        file,
        file_url,
        file_id,
        router,
    } = call;
    // base upload's truthiness: an empty file_url or file_id names no source at all
    let provided_url = file_url.filter(|url| !url.is_empty());
    let provided_id = file_id.filter(|file_id| !file_id.is_empty());
    let provider = raw_provider(&options)
        .map_err(|error| raised_ingest_error(IngestError::Setup(error), None, &deps.redactor))?;
    let file_data = resolve_file_data(file_data, file).map_err(|error| {
        raised_ingest_error(
            IngestError::File(error),
            provider.as_deref(),
            &deps.redactor,
        )
    })?;
    let steps = build_ingestion(options, deps, router).map_err(|error| {
        raised_ingest_error(
            IngestError::Setup(error),
            provider.as_deref(),
            &deps.redactor,
        )
    })?;
    run_ingest(
        &steps,
        file_data,
        provided_url.as_deref(),
        provided_id.as_deref(),
    )
    .await
    .map_err(|error| raised_ingest_error(error, provider.as_deref(), &deps.redactor))
}

// exception_type over original_exception: no status, no message attribute, and the type name only
// its replicate and cohere arms read
#[must_use]
pub fn raised_ingest_error(
    error: IngestError,
    provider: Option<&str>,
    redactor: &Redactor,
) -> RaisedIngestError {
    let raw = RawException {
        model: String::new(),
        custom_llm_provider: provider.unwrap_or_default().to_owned(),
        error_str: error.to_string(),
        status_code: None,
        status_code_is_synthesized: false,
        message: None,
        body: None,
        exception_type: error.exception_type().to_owned(),
    };
    let class = dispatch(&DispatchInput::Raw(Box::new(raw)), redactor);
    RaisedIngestError { error, class }
}

#[cfg(test)]
mod tests;
