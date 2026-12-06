use async_trait::async_trait;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

// get_data(table_name="team", query_type="find_unique") and TeamRepository.table.update(include={"object_permission": True})
#[async_trait]
pub trait TeamCallbackStore: Send + Sync {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, StoreError>;
    async fn write_metadata(
        &self,
        team_id: &str,
        metadata_json: &str,
    ) -> Result<Option<LiteLLMTeamTable>, StoreError>;
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the team table query failed: {0}")]
    Query(String),
    #[error("the stored team row cannot be decoded")]
    Record(#[source] betterlite_db::team_repository::decoder::TeamRecordError),
    #[error("the team metadata does not serialize")]
    Metadata(#[source] serde_json::Error),
    #[error("the written team metadata is not JSON")]
    Encode(#[source] serde_json::Error),
}
