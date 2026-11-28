use std::error::Error as StdError;
use std::fmt::{Display, Formatter, Result as FmtResult};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::rag::document::IngestionProvider;
use betterlite_config::rag::document::RAGIngestResponse;
use betterlite_config::rag::document::ingest::RAGIngestStatus;
use betterlite_core::rag::ingestion::chunk::ChunkError;
use betterlite_core::rag::ingestion::ocr::OcrError;
use betterlite_core::rag::ingestion::store::{StoreRequest, StoreResult};
use betterlite_core::rag::ingestion::upload::{FileData, UploadError, UploadedFile};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_server::rag_ingest_entry::IngestError;
use betterlite_server::rag_ingest_entry::entry::{
    FileObject, raised_ingest_error, resolve_file_data,
};
use betterlite_server::rag_ingest_entry::pipeline::{IngestSteps, run_ingest};
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use super::{FileDataInput, FileKeys, FileObjectInput, PipelineInput};

#[derive(Debug)]
struct ScriptFailure(String);

impl Display for ScriptFailure {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str(&self.0)
    }
}

impl StdError for ScriptFailure {}

fn file_data(input: &FileDataInput) -> Result<FileData, hex::FromHexError> {
    Ok(FileData {
        filename: input.filename.clone(),
        content: hex::decode(&input.content_hex)?,
        content_type: input.content_type.clone(),
    })
}

impl FileKeys {
    fn to_file_object(&self) -> FileObject {
        FileObject {
            filename: self.filename.clone(),
            content: self.content.clone(),
            content_type: self.content_type.clone(),
        }
    }
}

pub(crate) fn file_object(case: &FileObjectInput) -> HelperResult {
    let file_data = match case.file_data.as_ref() {
        Some(input) => Some(file_data(input).or_config_error()?),
        None => None,
    };
    let file = case.file.as_ref().map(FileKeys::to_file_object);
    match resolve_file_data(file_data, file) {
        Ok(Some(data)) => Ok(json!({
            "file_data": {
                "filename": data.filename,
                "content_hex": hex::encode(&data.content),
                "content_type": data.content_type,
            },
        })),
        Ok(None) => Ok(json!({"file_data": null})),
        Err(error) => {
            let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).or_value_error()?;
            let raised = raised_ingest_error(IngestError::File(error), Some("openai"), &redactor);
            Ok(json!({
                "raised": {
                    "kind": class_name(&raised.class),
                    "status": class_status(&raised.class),
                },
            }))
        }
    }
}

pub(crate) fn pipeline(runtime: &Runtime, case: &PipelineInput) -> HelperResult {
    let steps = ScriptedSteps::new(case)?;
    let file_data = match case.file_data.as_ref() {
        Some(input) => Some(file_data(input).or_config_error()?),
        None => None,
    };
    let outcome = runtime.block_on(run_ingest(&steps, file_data, None, case.file_id.as_deref()));
    let calls = steps.calls();
    match outcome {
        Ok(response) => Ok(json!({"response": response_value(&response), "calls": calls})),
        Err(error) => Ok(json!({
            "raised": {
                "kind": error.exception_type(),
                "status": null,
                "message": error.to_string(),
            },
            "calls": calls,
        })),
    }
}

fn response_value(response: &RAGIngestResponse) -> Value {
    json!({
        "id_prefixed": response.id.starts_with("ingest_"),
        "status": status_name(response.status),
        "vector_store_id": response.vector_store_id,
        "file_id": response.file_id,
        "error": response.error,
    })
}

fn status_name(status: RAGIngestStatus) -> &'static str {
    match status {
        RAGIngestStatus::Completed => "completed",
        RAGIngestStatus::InProgress => "in_progress",
        RAGIngestStatus::Failed => "failed",
    }
}

struct ScriptedSteps<'case> {
    case: &'case PipelineInput,
    class_name: &'static str,
    calls: Mutex<Vec<Value>>,
}

impl<'case> ScriptedSteps<'case> {
    fn new(case: &'case PipelineInput) -> Result<Self, Box<HelperError>> {
        let provider = IngestionProvider::from_wire_name(&case.provider)
            .ok_or("the pipeline provider is not one of the five RAG providers")
            .or_value_error()?;
        Ok(Self {
            case,
            class_name: provider.wire_name_and_class().1,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn record(&self, entry: Value) {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.push(entry);
    }

    fn calls(&self) -> Vec<Value> {
        let calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.clone()
    }
}

#[async_trait]
impl IngestSteps for ScriptedSteps<'_> {
    type Error = ScriptFailure;

    fn ingest_id(&self) -> &str {
        "ingest_scripted"
    }

    fn class_name(&self) -> &'static str {
        self.class_name
    }

    fn supports_existing_file_id(&self) -> bool {
        self.case.supports_existing_file_id
    }

    fn ocr_was_used(&self) -> bool {
        self.case.ocr_configured
    }

    async fn upload(
        &self,
        file_data: Option<FileData>,
        _file_url: Option<&str>,
        file_id: Option<&str>,
    ) -> Result<UploadedFile, UploadError> {
        if let Some(data) = file_data {
            return Ok(UploadedFile {
                filename: Some(data.filename),
                file_content: Some(data.content),
                content_type: Some(data.content_type),
                existing_file_id: None,
            });
        }
        if let Some(file_id) = file_id.filter(|id| !id.is_empty()) {
            return Ok(UploadedFile {
                filename: None,
                file_content: None,
                content_type: None,
                existing_file_id: Some(file_id.to_owned()),
            });
        }
        Err(UploadError::MissingSource)
    }

    async fn ocr(
        &self,
        file_content: Option<&[u8]>,
        content_type: Option<&str>,
    ) -> Result<Option<String>, OcrError> {
        self.record(json!({
            "step": "ocr",
            "file_content_hex": file_content.map(|bytes| hex::encode(bytes)),
            "content_type": content_type,
        }));
        if let Some(message) = &self.case.script.ocr_fail {
            return Err(OcrError::Failed {
                message: message.clone(),
            });
        }
        Ok(self.case.script.ocr_text.clone())
    }

    fn chunk(
        &self,
        text: Option<&str>,
        file_content: Option<&[u8]>,
        ocr_was_used: bool,
    ) -> Result<Vec<String>, ChunkError> {
        self.record(json!({
            "step": "chunk",
            "text": text,
            "file_content_hex": file_content.map(|bytes| hex::encode(bytes)),
            "ocr_was_used": ocr_was_used,
        }));
        Ok(self.case.script.chunks.clone())
    }

    async fn embed(&self, chunks: &[String]) -> Result<Option<Vec<Vec<f64>>>, ScriptFailure> {
        self.record(json!({"step": "embed", "chunks": chunks}));
        if let Some(message) = &self.case.script.embed_fail {
            return Err(ScriptFailure(message.clone()));
        }
        Ok(self.case.script.embeddings.clone())
    }

    async fn store(&self, request: StoreRequest<'_>) -> Result<StoreResult, ScriptFailure> {
        self.record(json!({
            "step": "store",
            "file_content_hex": request.file_content.map(|bytes| hex::encode(bytes)),
            "filename": request.filename,
            "content_type": request.content_type,
            "chunks": request.chunks,
            "embeddings": request.embeddings,
            "existing_file_id": request.existing_file_id,
        }));
        if let Some(message) = &self.case.script.store_fail {
            return Err(ScriptFailure(message.clone()));
        }
        Ok((
            self.case.script.vector_store_id.clone(),
            self.case.script.file_id.clone(),
        ))
    }
}
