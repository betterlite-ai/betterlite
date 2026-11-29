#![cfg(test)]

use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_config::rag::document::ingest::RAGIngestStatus;
use betterlite_core::rag::ingestion::chunk::ChunkError;
use betterlite_core::rag::ingestion::ocr::OcrError;
use betterlite_core::rag::ingestion::store::{StoreRequest, StoreResult};
use betterlite_core::rag::ingestion::upload::{FileData, UploadError, UploadedFile};
use thiserror::Error;

use super::{IngestSteps, run_ingest};
use crate::rag_ingest_entry::IngestError;

#[derive(Debug, Error)]
#[error("{0}")]
struct ScriptError(String);

enum ScriptedUpload {
    Ok(UploadedFile),
    MissingSource,
}

#[derive(Clone, Copy, Default)]
enum OcrUsed {
    #[default]
    No,
    Yes,
}

struct ScriptedSteps {
    upload_result: ScriptedUpload,
    ocr_text: Option<String>,
    ocr_failure: Option<String>,
    chunks: Vec<String>,
    chunk_failure: bool,
    embeddings: Option<Vec<Vec<f64>>>,
    embed_failure: Option<String>,
    stored: StoreResult,
    store_failure: Option<String>,
    supports_existing_file_id: bool,
    ocr_was_used: OcrUsed,
    calls: Mutex<Vec<String>>,
}

impl ScriptedSteps {
    fn new() -> Self {
        Self {
            upload_result: ScriptedUpload::Ok(UploadedFile {
                filename: Some("notes.txt".to_owned()),
                file_content: Some(b"hello".to_vec()),
                content_type: Some("text/plain".to_owned()),
                existing_file_id: None,
            }),
            ocr_text: None,
            ocr_failure: None,
            chunks: vec!["hello".to_owned()],
            chunk_failure: false,
            embeddings: Some(vec![vec![0.5_f64]]),
            embed_failure: None,
            stored: (Some("vs-1".to_owned()), Some("file-1".to_owned())),
            store_failure: None,
            supports_existing_file_id: true,
            ocr_was_used: OcrUsed::No,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, call: String) {
        self.calls.lock().expect("the call log").push(call);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("the call log").clone()
    }
}

#[async_trait]
impl IngestSteps for ScriptedSteps {
    type Error = ScriptError;

    fn ingest_id(&self) -> &'static str {
        "ingest_scripted"
    }

    fn class_name(&self) -> &'static str {
        "OpenAIRAGIngestion"
    }

    fn supports_existing_file_id(&self) -> bool {
        self.supports_existing_file_id
    }

    fn ocr_was_used(&self) -> bool {
        matches!(self.ocr_was_used, OcrUsed::Yes)
    }

    async fn upload(
        &self,
        file_data: Option<FileData>,
        _file_url: Option<&str>,
        _file_id: Option<&str>,
    ) -> Result<UploadedFile, UploadError> {
        self.record(format!("upload:{}", file_data.is_some()));
        match &self.upload_result {
            ScriptedUpload::Ok(uploaded) => Ok(uploaded.clone()),
            ScriptedUpload::MissingSource => Err(UploadError::MissingSource),
        }
    }

    async fn ocr(
        &self,
        file_content: Option<&[u8]>,
        _content_type: Option<&str>,
    ) -> Result<Option<String>, OcrError> {
        self.record(format!("ocr:{}", file_content.is_some()));
        if let Some(message) = &self.ocr_failure {
            return Err(OcrError::Failed {
                message: message.clone(),
            });
        }
        Ok(self.ocr_text.clone())
    }

    fn chunk(
        &self,
        text: Option<&str>,
        _file_content: Option<&[u8]>,
        ocr_was_used: bool,
    ) -> Result<Vec<String>, ChunkError> {
        self.record(format!("chunk:{ocr_was_used}:{}", text.is_some()));
        if self.chunk_failure {
            let source =
                serde_json::from_str::<Vec<String>>("not json").expect_err("a parse failure");
            return Err(ChunkError::Strategy(source));
        }
        Ok(self.chunks.clone())
    }

    async fn embed(&self, chunks: &[String]) -> Result<Option<Vec<Vec<f64>>>, ScriptError> {
        self.record(format!("embed:{}", chunks.len()));
        if let Some(message) = &self.embed_failure {
            return Err(ScriptError(message.clone()));
        }
        Ok(self.embeddings.clone())
    }

    async fn store(&self, request: StoreRequest<'_>) -> Result<StoreResult, ScriptError> {
        self.record(format!("store:{:?}", request.existing_file_id));
        if let Some(message) = &self.store_failure {
            return Err(ScriptError(message.clone()));
        }
        Ok(self.stored.clone())
    }
}

fn file_data() -> FileData {
    FileData {
        filename: "notes.txt".to_owned(),
        content: b"hello".to_vec(),
        content_type: "text/plain".to_owned(),
    }
}

#[tokio::test]
async fn completed_response_carries_both_stored_ids() {
    let steps = ScriptedSteps::new();
    let response = run_ingest(&steps, Some(file_data()), None, None)
        .await
        .expect("the pipeline runs");
    assert_eq!(response.id, "ingest_scripted");
    assert!(matches!(response.status, RAGIngestStatus::Completed));
    assert_eq!(response.vector_store_id.as_deref(), Some("vs-1"));
    assert_eq!(response.file_id.as_deref(), Some("file-1"));
    assert!(response.error.is_none());
    assert_eq!(
        steps.calls(),
        vec![
            "upload:true",
            "ocr:true",
            "chunk:false:false",
            "embed:1",
            "store:None"
        ]
    );
}

#[tokio::test]
async fn completed_empty_store_file_id_falls_back_to_the_existing_one() {
    let mut steps = ScriptedSteps::new();
    steps.stored = (Some("vs-1".to_owned()), Some(String::new()));
    steps.upload_result = ScriptedUpload::Ok(UploadedFile {
        filename: None,
        file_content: None,
        content_type: None,
        existing_file_id: Some("file-existing".to_owned()),
    });
    let response = run_ingest(&steps, None, None, Some("file-existing"))
        .await
        .expect("the pipeline runs");
    assert!(matches!(response.status, RAGIngestStatus::Completed));
    assert_eq!(response.file_id.as_deref(), Some("file-existing"));
    assert_eq!(steps.calls()[4], "store:Some(\"file-existing\")");
}

#[tokio::test]
async fn completed_empty_existing_id_is_kept_as_given() {
    let mut steps = ScriptedSteps::new();
    steps.stored = (Some("vs-1".to_owned()), None);
    steps.upload_result = ScriptedUpload::Ok(UploadedFile {
        filename: None,
        file_content: None,
        content_type: None,
        existing_file_id: Some(String::new()),
    });
    let response = run_ingest(&steps, None, None, Some(""))
        .await
        .expect("the pipeline runs");
    assert_eq!(response.file_id.as_deref(), Some(""));
}

#[tokio::test]
async fn completed_missing_store_ids_become_empty_and_none() {
    let mut steps = ScriptedSteps::new();
    steps.stored = (None, None);
    let response = run_ingest(&steps, Some(file_data()), None, None)
        .await
        .expect("the pipeline runs");
    assert_eq!(response.vector_store_id.as_deref(), Some(""));
    assert!(response.file_id.is_none());
}

#[tokio::test]
async fn upload_error_is_returned_before_any_step() {
    let mut steps = ScriptedSteps::new();
    steps.upload_result = ScriptedUpload::MissingSource;
    let failure = run_ingest(&steps, None, None, None)
        .await
        .expect_err("an upload error is raised");
    assert!(matches!(
        failure,
        IngestError::Upload(UploadError::MissingSource)
    ));
    assert_eq!(steps.calls(), vec!["upload:false"]);
}

#[tokio::test]
async fn existing_file_is_rejected_for_a_provider_that_cannot_use_it() {
    let mut steps = ScriptedSteps::new();
    steps.supports_existing_file_id = false;
    steps.upload_result = ScriptedUpload::Ok(UploadedFile {
        filename: None,
        file_content: None,
        content_type: None,
        existing_file_id: Some("file-existing".to_owned()),
    });
    let response = run_ingest(&steps, None, None, Some("file-existing"))
        .await
        .expect("a failed pipeline is a response");
    assert!(matches!(response.status, RAGIngestStatus::Failed));
    assert_eq!(
        response.error.as_deref(),
        Some(
            "OpenAIRAGIngestion does not support ingesting an existing file_id. Upload file data or provide file_url instead."
        )
    );
    assert_eq!(response.vector_store_id.as_deref(), Some(""));
    assert!(response.file_id.is_none());
    assert_eq!(steps.calls(), vec!["upload:false"]);
}

#[tokio::test]
async fn existing_file_with_an_empty_id_is_not_rejected() {
    let mut steps = ScriptedSteps::new();
    steps.supports_existing_file_id = false;
    steps.upload_result = ScriptedUpload::Ok(UploadedFile {
        filename: None,
        file_content: None,
        content_type: None,
        existing_file_id: Some(String::new()),
    });
    let response = run_ingest(&steps, None, None, Some(""))
        .await
        .expect("the pipeline runs");
    assert!(matches!(response.status, RAGIngestStatus::Completed));
    assert_eq!(response.file_id.as_deref(), Some("file-1"));
}

#[tokio::test]
async fn failed_response_names_the_ocr_error() {
    let mut steps = ScriptedSteps::new();
    steps.ocr_failure = Some("OCR exploded".to_owned());
    let response = run_ingest(&steps, Some(file_data()), None, None)
        .await
        .expect("a failed pipeline is a response");
    assert!(matches!(response.status, RAGIngestStatus::Failed));
    assert_eq!(response.error.as_deref(), Some("OCR exploded"));
    assert_eq!(response.vector_store_id.as_deref(), Some(""));
    assert!(response.file_id.is_none());
    assert_eq!(steps.calls(), vec!["upload:true", "ocr:true"]);
}

#[tokio::test]
async fn failed_response_names_the_chunk_error() {
    let mut steps = ScriptedSteps::new();
    steps.chunk_failure = true;
    let response = run_ingest(&steps, Some(file_data()), None, None)
        .await
        .expect("a failed pipeline is a response");
    assert_eq!(
        response.error.as_deref(),
        Some("the chunking strategy does not match its declared shape")
    );
    assert_eq!(steps.calls()[2], "chunk:false:false");
}

#[tokio::test]
async fn failed_response_names_the_embed_error() {
    let mut steps = ScriptedSteps::new();
    steps.embed_failure = Some("embed broke".to_owned());
    let response = run_ingest(&steps, Some(file_data()), None, None)
        .await
        .expect("a failed pipeline is a response");
    assert_eq!(response.error.as_deref(), Some("embed broke"));
    assert_eq!(steps.calls().len(), 4);
}

#[tokio::test]
async fn failed_response_names_the_store_error() {
    let mut steps = ScriptedSteps::new();
    steps.store_failure = Some("store broke".to_owned());
    let response = run_ingest(&steps, Some(file_data()), None, None)
        .await
        .expect("a failed pipeline is a response");
    assert_eq!(response.error.as_deref(), Some("store broke"));
    assert_eq!(steps.calls().len(), 5);
}

#[tokio::test]
async fn ocr_flag_follows_the_configured_ocr_config() {
    let mut steps = ScriptedSteps::new();
    steps.ocr_was_used = OcrUsed::Yes;
    run_ingest(&steps, Some(file_data()), None, None)
        .await
        .expect("the pipeline runs");
    assert_eq!(steps.calls()[2], "chunk:true:false");
}

#[tokio::test]
async fn ocr_flag_ignores_the_ocr_text() {
    let mut steps = ScriptedSteps::new();
    steps.ocr_was_used = OcrUsed::No;
    steps.ocr_text = Some("text from ocr".to_owned());
    run_ingest(&steps, Some(file_data()), None, None)
        .await
        .expect("the pipeline runs");
    assert_eq!(steps.calls()[2], "chunk:false:true");
}
