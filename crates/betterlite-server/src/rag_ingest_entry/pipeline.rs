use std::error::Error as StdError;
use std::fmt::Display;

use async_trait::async_trait;
use betterlite_config::rag::document::RAGIngestResponse;
use betterlite_config::rag::document::ingest::RAGIngestStatus;
use betterlite_core::rag::ingestion::chunk::ChunkError;
use betterlite_core::rag::ingestion::ocr::OcrError;
use betterlite_core::rag::ingestion::store::{StoreRequest, StoreResult};
use betterlite_core::rag::ingestion::upload::{FileData, UploadError, UploadedFile};
use thiserror::Error;
use tracing::error;

use crate::rag_ingest_entry::IngestError;

// BaseRAGIngestion's step calls, so run_ingest runs against a provider or a scripted fake
#[async_trait]
pub trait IngestSteps: Send + Sync {
    type Error: StdError + Send + Sync + 'static;

    fn ingest_id(&self) -> &str;

    fn class_name(&self) -> &'static str;

    fn supports_existing_file_id(&self) -> bool;

    fn ocr_was_used(&self) -> bool;

    async fn upload(
        &self,
        file_data: Option<FileData>,
        file_url: Option<&str>,
        file_id: Option<&str>,
    ) -> Result<UploadedFile, UploadError>;

    async fn ocr(
        &self,
        file_content: Option<&[u8]>,
        content_type: Option<&str>,
    ) -> Result<Option<String>, OcrError>;

    fn chunk(
        &self,
        text: Option<&str>,
        file_content: Option<&[u8]>,
        ocr_was_used: bool,
    ) -> Result<Vec<String>, ChunkError>;

    async fn embed(&self, chunks: &[String]) -> Result<Option<Vec<Vec<f64>>>, Self::Error>;

    async fn store(&self, request: StoreRequest<'_>) -> Result<StoreResult, Self::Error>;
}

// the text of a step failure after upload, which the failed response carries and nothing else reads
#[derive(Debug, Error)]
#[error("{message}")]
struct StepError {
    message: String,
}

impl StepError {
    fn of<E>(error: &E) -> Self
    where
        E: Display,
    {
        Self {
            message: error.to_string(),
        }
    }
}

// BaseRAGIngestion.ingest: upload first, then every later failure becomes a failed response
pub async fn run_ingest<S>(
    steps: &S,
    file_data: Option<FileData>,
    file_url: Option<&str>,
    file_id: Option<&str>,
) -> Result<RAGIngestResponse, IngestError>
where
    S: IngestSteps,
{
    let uploaded = steps
        .upload(file_data, file_url, file_id)
        .await
        .map_err(IngestError::Upload)?;
    match run_steps(steps, uploaded).await {
        Ok(response) => Ok(response),
        Err(failure) => Ok(failed_response(steps.ingest_id(), failure.to_string())),
    }
}

async fn run_steps<S>(steps: &S, uploaded: UploadedFile) -> Result<RAGIngestResponse, StepError>
where
    S: IngestSteps,
{
    let UploadedFile {
        filename,
        file_content,
        content_type,
        existing_file_id,
    } = uploaded;
    check_existing_file(steps, existing_file_id.as_deref())?;
    let chunks = run_ocr_chunk(steps, file_content.as_deref(), content_type.as_deref()).await?;
    let embeddings = steps
        .embed(&chunks)
        .await
        .map_err(|error| StepError::of(&error))?;
    let stored = steps
        .store(StoreRequest {
            file_content: file_content.as_deref(),
            filename: filename.as_deref(),
            content_type: content_type.as_deref(),
            chunks: &chunks,
            embeddings: embeddings.as_deref(),
            existing_file_id: existing_file_id.as_deref(),
        })
        .await
        .map_err(|error| StepError::of(&error))?;
    Ok(completed_response(
        steps.ingest_id(),
        stored,
        existing_file_id,
    ))
}

// the existing-file check is the first thing inside Python's try block, so it fails before OCR
fn check_existing_file<S>(steps: &S, existing_file_id: Option<&str>) -> Result<(), StepError>
where
    S: IngestSteps,
{
    if existing_file_id.is_some_and(|file_id| !file_id.is_empty())
        && !steps.supports_existing_file_id()
    {
        return Err(StepError {
            message: existing_file_message(steps.class_name()),
        });
    }
    Ok(())
}

async fn run_ocr_chunk<S>(
    steps: &S,
    file_content: Option<&[u8]>,
    content_type: Option<&str>,
) -> Result<Vec<String>, StepError>
where
    S: IngestSteps,
{
    let text = steps
        .ocr(file_content, content_type)
        .await
        .map_err(|error| StepError::of(&error))?;
    steps
        .chunk(text.as_deref(), file_content, steps.ocr_was_used())
        .map_err(|error| StepError::of(&error))
}

fn completed_response(
    id: &str,
    stored: StoreResult,
    existing_file_id: Option<String>,
) -> RAGIngestResponse {
    RAGIngestResponse {
        id: id.to_owned(),
        status: RAGIngestStatus::Completed,
        vector_store_id: Some(stored.0.unwrap_or_default()),
        // Python's `result_file_id or existing_file_id`: an empty stored id falls back, both absent stay None
        file_id: stored
            .1
            .filter(|file_id| !file_id.is_empty())
            .or(existing_file_id),
        error: None,
    }
}

// the class name is the Python class LiteLLM formats into the ValueError, not the provider's wire name
fn existing_file_message(class_name: &str) -> String {
    format!(
        "{class_name} does not support ingesting an existing file_id. Upload file data or provide file_url instead."
    )
}

fn failed_response(id: &str, text: String) -> RAGIngestResponse {
    error!("RAG Pipeline failed: {text}");
    RAGIngestResponse {
        id: id.to_owned(),
        status: RAGIngestStatus::Failed,
        vector_store_id: Some(String::new()),
        file_id: None,
        error: Some(text),
    }
}

mod tests;
