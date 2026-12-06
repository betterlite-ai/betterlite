use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::DeletedVerificationToken;

use super::source::{KeyInfoSource, KeyInfoSourceError};

// _find_deleted_key_info: the latest archived row for the hash, typed as the archive model
pub async fn find_deleted_key_info<S>(
    source: &S,
    hashed_key: Option<&str>,
) -> Result<Option<DeletedVerificationToken>, KeyInfoSourceError>
where
    S: KeyInfoSource + Sync,
{
    let Some(row) = source.find_deleted(hashed_key).await? else {
        return Ok(None);
    };
    let text = serde_json::to_string(&JsonData::Object(row)).map_err(KeyInfoSourceError::Row)?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(KeyInfoSourceError::Row)
}
