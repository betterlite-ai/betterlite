use std::error::Error as StdError;

use async_trait::async_trait;
use betterlite_config::rag::document::RAGIngestResponse;
use betterlite_config::rag::document::ingest::RAGIngestStatus;
use betterlite_core::rag::ingestion::chunk::ChunkError;
use betterlite_core::rag::ingestion::ocr::OcrError;
use betterlite_core::rag::ingestion::store::{StoreRequest, StoreResult};
use betterlite_core::rag::ingestion::upload::{FileData, UploadError, UploadedFile};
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
        Err(text) => Ok(failed_response(steps.ingest_id(), text)),
    }
}

async fn run_steps<S>(steps: &S, uploaded: UploadedFile) -> Result<RAGIngestResponse, String>
where
    S: IngestSteps,
{
    let UploadedFile {
        filename,
        file_content,
        content_type,
        existing_file_id,
    } = uploaded;
    if existing_file_id
        .as_deref()
        .is_some_and(|file_id| !file_id.is_empty())
        && !steps.supports_existing_file_id()
    {
        return Err(existing_file_message(steps.class_name()));
    }
    let text = steps
        .ocr(file_content.as_deref(), content_type.as_deref())
        .await
        .map_err(|failure| failure.to_string())?;
    let chunks = steps
        .chunk(
            text.as_deref(),
            file_content.as_deref(),
            steps.ocr_was_used(),
        )
        .map_err(|failure| failure.to_string())?;
    let embeddings = steps
        .embed(&chunks)
        .await
        .map_err(|failure| failure.to_string())?;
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
        .map_err(|failure| failure.to_string())?;
    Ok(RAGIngestResponse {
        id: steps.ingest_id().to_owned(),
        status: RAGIngestStatus::Completed,
        vector_store_id: Some(stored.0.unwrap_or_default()),
        file_id: stored
            .1
            .filter(|file_id| !file_id.is_empty())
            .or(existing_file_id.filter(|file_id| !file_id.is_empty())),
        error: None,
    })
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

#[cfg(test)]
mod tests;
