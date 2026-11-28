pub mod build;
pub mod deps;

use async_trait::async_trait;
use betterlite_config::rag::document::IngestionProvider;
use betterlite_core::rag::gemini_ingestion::EmbedStep as _;
use betterlite_core::rag::gemini_ingestion::{GeminiIngestion, GeminiIngestionError};
use betterlite_core::rag::ingestion::IngestionState;
use betterlite_core::rag::ingestion::chunk::ChunkError;
use betterlite_core::rag::ingestion::ocr::OcrError;
use betterlite_core::rag::ingestion::store::{RagStore as _, StoreRequest, StoreResult};
use betterlite_core::rag::ingestion::upload::{FileData, UploadError, UploadedFile};
use betterlite_core::rag::openai_ingestion::{OpenAiIngestion, OpenAiIngestionError};
use betterlite_core::rag::vertex_ingestion::VertexIngestion;
use betterlite_core::rag::vertex_ingestion::error::VertexIngestionError;
use betterlite_rag::bedrock_provisioning::ingest::{
    BedrockIngest, IngestError as BedrockIngestError,
};
use betterlite_rag::bedrock_provisioning::transport::{HttpRagTransport, HttpRagTransportError};
use betterlite_rag::s3_vectors_ingestion::S3VectorsError;
use betterlite_rag::s3_vectors_workflow::workflow::signed::SignedS3Vectors;
use betterlite_rag::s3_vectors_workflow::workflow::{S3VectorsWorkflow, WorkflowError};
use thiserror::Error;

use self::deps::SharedEmbedder;
use crate::rag_ingest_entry::pipeline::IngestSteps;

// _execute_ingest_pipeline's five providers as one explicit list, each with the state B3451 built;
// the payloads are boxed so the variants stay the same size, since variant_size_differences denies a 3x gap
pub enum ProviderIngestion<'deps> {
    OpenAi(Box<OpenAiIngestion>),
    Bedrock(
        Box<IngestionState>,
        Box<BedrockIngest<'deps, HttpRagTransport>>,
    ),
    Gemini(Box<GeminiIngestion>),
    S3Vectors(
        Box<IngestionState>,
        Box<S3VectorsWorkflow<SignedS3Vectors<'deps, HttpRagTransport>, SharedEmbedder>>,
    ),
    Vertex(Box<IngestionState>, Box<VertexIngestion>),
}

#[derive(Debug, Error)]
pub enum ProviderStepError {
    #[error(transparent)]
    OpenAi(#[from] OpenAiIngestionError),
    #[error(transparent)]
    Bedrock(#[from] BedrockIngestError<HttpRagTransportError>),
    #[error(transparent)]
    Gemini(#[from] GeminiIngestionError),
    #[error(transparent)]
    S3Vectors(#[from] WorkflowError<S3VectorsError<HttpRagTransportError>>),
    #[error(transparent)]
    Vertex(#[from] VertexIngestionError),
}

impl ProviderIngestion<'_> {
    #[must_use]
    pub fn provider(&self) -> IngestionProvider {
        match self {
            Self::OpenAi(_) => IngestionProvider::Openai,
            Self::Bedrock(..) => IngestionProvider::Bedrock,
            Self::Gemini(_) => IngestionProvider::Gemini,
            Self::S3Vectors(..) => IngestionProvider::S3Vectors,
            Self::Vertex(..) => IngestionProvider::VertexAi,
        }
    }

    #[must_use]
    pub fn state(&self) -> &IngestionState {
        match self {
            Self::OpenAi(provider) => &provider.state,
            Self::Bedrock(state, _) => state,
            Self::Gemini(provider) => &provider.state,
            Self::S3Vectors(state, _) => state,
            Self::Vertex(state, _) => state,
        }
    }
}

#[async_trait]
impl IngestSteps for ProviderIngestion<'_> {
    type Error = ProviderStepError;

    fn ingest_id(&self) -> &str {
        &self.state().ingest_id
    }

    fn class_name(&self) -> &'static str {
        self.provider().wire_name_and_class().1
    }

    fn supports_existing_file_id(&self) -> bool {
        match self {
            Self::OpenAi(_) => OpenAiIngestion::SUPPORTS_EXISTING_FILE_ID,
            Self::Bedrock(..) => false,
            Self::Gemini(_) => GeminiIngestion::SUPPORTS_EXISTING_FILE_ID,
            Self::S3Vectors(..) => false,
            Self::Vertex(..) => VertexIngestion::SUPPORTS_EXISTING_FILE_ID,
        }
    }

    fn ocr_was_used(&self) -> bool {
        self.state().ocr_config.is_some()
    }

    async fn upload(
        &self,
        file_data: Option<FileData>,
        file_url: Option<&str>,
        file_id: Option<&str>,
    ) -> Result<UploadedFile, UploadError> {
        self.state().upload(file_data, file_url, file_id).await
    }

    async fn ocr(
        &self,
        file_content: Option<&[u8]>,
        content_type: Option<&str>,
    ) -> Result<Option<String>, OcrError> {
        self.state().ocr(file_content, content_type).await
    }

    fn chunk(
        &self,
        text: Option<&str>,
        file_content: Option<&[u8]>,
        ocr_was_used: bool,
    ) -> Result<Vec<String>, ChunkError> {
        self.state().chunk(text, file_content, ocr_was_used)
    }

    async fn embed(&self, chunks: &[String]) -> Result<Option<Vec<Vec<f64>>>, ProviderStepError> {
        match self {
            Self::OpenAi(provider) => Ok(provider.embed(chunks)),
            Self::Bedrock(_, ingest) => Ok(ingest.provisioner.lock().await.embed(chunks)),
            Self::Gemini(provider) => Ok(provider.embed(chunks)),
            Self::S3Vectors(_, workflow) => Ok(workflow.embed(chunks).await?),
            Self::Vertex(_, provider) => Ok(provider.embed(chunks)),
        }
    }

    async fn store(&self, request: StoreRequest<'_>) -> Result<StoreResult, ProviderStepError> {
        match self {
            Self::OpenAi(provider) => Ok(provider.store(request).await?),
            Self::Bedrock(_, ingest) => Ok(ingest.store(request).await?),
            Self::Gemini(provider) => Ok(provider.store(request).await?),
            Self::S3Vectors(_, workflow) => Ok(workflow.store(request).await?),
            Self::Vertex(_, provider) => Ok(provider.store(request).await?),
        }
    }
}

#[cfg(test)]
mod tests;
