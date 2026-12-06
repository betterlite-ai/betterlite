use std::future::Future;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::resource_rows::access_group::AccessGroupTable;

use super::error::{AccessGroupReadError, required_list};
use super::projection::response_lists;
use super::protocols::records::AccessGroupRecord;

// B734's cache write behind the one call this module makes
pub trait AccessGroupRecordCache: Send + Sync {
    fn cache_access_group(
        &self,
        access_group_id: &str,
        table: &AccessGroupTable,
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send;
}

impl AccessGroupRecordCache for AuthInvalidation {
    fn cache_access_group(
        &self,
        access_group_id: &str,
        table: &AccessGroupTable,
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        self.cache_access_object(access_group_id, table)
    }
}

// record.dict() through LiteLLM_AccessGroupTable: every list column is required, so a null one is a validation error
pub fn record_to_access_group_table(
    record: &AccessGroupRecord,
) -> Result<AccessGroupTable, AccessGroupReadError> {
    let lists = response_lists(record)?;
    let assigned_team_ids =
        required_list(record.assigned_team_ids.as_deref(), "assigned_team_ids")?;
    Ok(AccessGroupTable {
        access_group_id: record.access_group_id.clone(),
        access_group_name: record.access_group_name.clone(),
        description: record.description.clone(),
        access_model_names: lists.access_model_names,
        access_mcp_server_ids: lists.access_mcp_server_ids,
        access_agent_ids: lists.access_agent_ids,
        assigned_team_ids,
        assigned_key_ids: lists.assigned_key_ids,
        created_at: Some(Timestamp::Naive(record.created_at)),
        created_by: record.created_by.clone(),
        updated_at: Some(Timestamp::Naive(record.updated_at)),
        updated_by: record.updated_by.clone(),
    })
}

pub async fn cache_access_group_record<Cache>(
    cache: &Cache,
    record: &AccessGroupRecord,
) -> Result<(), AccessGroupReadError>
where
    Cache: AccessGroupRecordCache + ?Sized,
{
    let table = record_to_access_group_table(record)?;
    cache
        .cache_access_group(&record.access_group_id, &table)
        .await?;
    Ok(())
}
