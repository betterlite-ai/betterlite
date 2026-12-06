use std::future::Future;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::resource_rows::access_group::AccessGroupTable;

use super::error::AccessGroupReadError;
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
#[must_use]
pub fn record_to_access_group_table(
    record: &AccessGroupRecord,
) -> Result<AccessGroupTable, AccessGroupReadError> {
    let Some(access_model_names) = record.access_model_names.clone() else {
        return Err(AccessGroupReadError::InvalidStoredRow {
            field: "access_model_names",
        });
    };
    let Some(access_mcp_server_ids) = record.access_mcp_server_ids.clone() else {
        return Err(AccessGroupReadError::InvalidStoredRow {
            field: "access_mcp_server_ids",
        });
    };
    let Some(access_agent_ids) = record.access_agent_ids.clone() else {
        return Err(AccessGroupReadError::InvalidStoredRow {
            field: "access_agent_ids",
        });
    };
    let Some(assigned_team_ids) = record.assigned_team_ids.clone() else {
        return Err(AccessGroupReadError::InvalidStoredRow {
            field: "assigned_team_ids",
        });
    };
    let Some(assigned_key_ids) = record.assigned_key_ids.clone() else {
        return Err(AccessGroupReadError::InvalidStoredRow {
            field: "assigned_key_ids",
        });
    };
    Ok(AccessGroupTable {
        access_group_id: record.access_group_id.clone(),
        access_group_name: record.access_group_name.clone(),
        description: record.description.clone(),
        access_model_names,
        access_mcp_server_ids,
        access_agent_ids,
        assigned_team_ids,
        assigned_key_ids,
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
