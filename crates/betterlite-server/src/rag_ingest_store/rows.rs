use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_models::model_registration::JsonObject;
use thiserror::Error;

use crate::api::vector_management_write::error::ManagementWriteError;

// the vector_store_metadata column as B858's row hands it over: JSON text or an already decoded object
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredMetadata {
    Text(String),
    Object(JsonObject),
}

// the part of a managed vector store row this module reads
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredVectorStore {
    pub vector_store_metadata: Option<StoredMetadata>,
}

// create_vector_store_in_db's arguments after the RAG ingest defaults filled them in
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewVectorStoreRow {
    pub vector_store_id: String,
    pub custom_llm_provider: String,
    pub vector_store_name: String,
    pub vector_store_description: String,
    pub vector_store_metadata: JsonObject,
    pub litellm_params: Option<JsonObject>,
    pub team_id: Option<String>,
    pub user_id: Option<String>,
}

#[derive(Debug, Error)]
pub enum RowError {
    #[error(transparent)]
    Table(#[from] TableError),
    #[error(transparent)]
    Management(#[from] ManagementWriteError),
    #[error("the stored vector store row could not be decoded: {0}")]
    Decode(#[source] serde_json::Error),
    #[error("the stored vector store metadata is neither a JSON object nor a JSON string")]
    MetadataShape,
}

// the three managed vector store row operations the save makes, so a test answers them without Postgres
#[async_trait]
pub trait VectorStoreRows: Send + Sync {
    async fn find(&self, vector_store_id: &str) -> Result<Option<StoredVectorStore>, RowError>;

    async fn create(&self, row: NewVectorStoreRow) -> Result<(), RowError>;

    async fn replace_metadata(
        &self,
        vector_store_id: &str,
        metadata_json: String,
    ) -> Result<(), RowError>;
}
