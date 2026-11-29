use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use serde::Deserialize;

use crate::api::vector_management_boundaries::rows::VectorStoreRows as ManagedRows;
use crate::api::vector_management_read::database::PostgresVectorDatabase;
use crate::api::vector_management_write::rows::{VectorStoreChanges, VectorStoreWrites as _};
use crate::api::vector_management_write::{NewVectorStore, create_vector_store_in_db};

use super::rows::{
    NewVectorStoreRow, RowError, StoredMetadata, StoredVectorStore, VectorStoreRows,
};

// B726's managed vector store rows and B1069's create, behind this module's port
pub struct PostgresVectorStoreRows {
    pub database: PostgresVectorDatabase,
}

#[async_trait]
impl VectorStoreRows for PostgresVectorStoreRows {
    #[cfg_attr(test, mutants::skip)]
    async fn find(&self, vector_store_id: &str) -> Result<Option<StoredVectorStore>, RowError> {
        let found = ManagedRows::find_unique(&self.database, vector_store_id).await?;
        let Some(row) = found else {
            return Ok(None);
        };
        let metadata = stored_metadata(&row)?;
        Ok(Some(StoredVectorStore {
            vector_store_metadata: metadata,
        }))
    }

    #[cfg_attr(test, mutants::skip)]
    async fn create(&self, row: NewVectorStoreRow) -> Result<(), RowError> {
        let request = NewVectorStore {
            vector_store_id: row.vector_store_id,
            custom_llm_provider: row.custom_llm_provider,
            vector_store_name: Some(row.vector_store_name),
            vector_store_description: Some(row.vector_store_description),
            vector_store_metadata: Some(Json::Object(row.vector_store_metadata)),
            litellm_params: row.litellm_params,
            litellm_credential_name: None,
            team_id: row.team_id,
            user_id: row.user_id,
        };
        create_vector_store_in_db(Some(&self.database), None, request).await?;
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    async fn replace_metadata(
        &self,
        vector_store_id: &str,
        metadata_json: String,
    ) -> Result<(), RowError> {
        let changes = VectorStoreChanges {
            custom_llm_provider: None,
            vector_store_name: None,
            vector_store_description: None,
            vector_store_metadata: Some(Some(metadata_json)),
        };
        self.database.update(vector_store_id, changes).await?;
        Ok(())
    }
}

// the metadata column as the row holds it: a JSON string stays a string, an object an object
#[cfg_attr(test, mutants::skip)]
fn stored_metadata(row: &LiteLlmManagedVectorStore) -> Result<Option<StoredMetadata>, RowError> {
    let text = serde_json::to_string(row).map_err(RowError::Decode)?;
    let stored: StoredRow = serde_json::from_str(&text).map_err(RowError::Decode)?;
    match stored.vector_store_metadata {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(json)) => Ok(Some(StoredMetadata::Text(json))),
        Some(Json::Object(fields)) => Ok(Some(StoredMetadata::Object(fields))),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_)) => Err(RowError::MetadataShape),
    }
}

// B858's row record, decoded again so its untyped metadata column becomes this module's type
#[derive(Debug, Deserialize)]
struct StoredRow {
    #[serde(default)]
    vector_store_metadata: Option<Json>,
}
