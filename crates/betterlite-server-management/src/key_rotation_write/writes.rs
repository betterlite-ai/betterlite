use std::slice::from_ref;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::{DateTime, Utc};
use deadpool_postgres::GenericClient as _;
use tokio_postgres::Row as StoredRow;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::key_archive::KeyArchiveError;
use crate::key_archive::clock::ArchiveClock;
use crate::key_archive::persist_deleted_verification_tokens as persist_deleted_tokens; // ast-grep-ignore: no-long-names
use crate::key_patch_fields::Row;
use crate::key_patch_fields::error::KeyPatchError;
use crate::key_patch_fields::transaction::update_statement;
use betterlite_server_base::audit_events::identity::CallerIdentity;

const UPSERT_DEPRECATED_SQL: &str = "INSERT INTO \"LiteLLM_DeprecatedVerificationToken\" (\"id\", \"token\", \"active_token_id\", \"revoke_at\") VALUES ($1, $2, $3, $4) ON CONFLICT (\"token\") DO UPDATE SET \"active_token_id\" = EXCLUDED.\"active_token_id\", \"revoke_at\" = EXCLUDED.\"revoke_at\"";

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("the old key row could not be archived")]
    Archive(#[from] KeyArchiveError),
    #[error("the deprecated key row could not be written")]
    Deprecated(#[source] DbError),
    #[error("the key row update could not be built")]
    Patch(#[from] KeyPatchError),
    #[error("the key row update could not be converted")]
    Json(#[from] serde_json::Error),
    #[error("the database session could not be opened")]
    Session(#[source] DbError),
    #[error("the key row update failed")]
    Update(#[source] DbError),
    #[error("the updated key row is not a JSON object")]
    Row,
}
pub async fn archive_old_key(
    store: &PostgresStore,
    old: &LiteLLMVerificationToken,
    caller: &CallerIdentity,
    changed_by: Option<&str>,
    clock: &dyn ArchiveClock,
) -> Result<(), WriteError> {
    let client = store.session().await.map_err(WriteError::Session)?;
    persist_deleted_tokens(&client, from_ref(old), caller, changed_by, clock).await?;
    Ok(())
}
pub async fn upsert_deprecated_key(
    store: &PostgresStore,
    old_hash: &str,
    new_hash: &str,
    revoke_at: DateTime<Utc>,
) -> Result<(), WriteError> {
    let client = store.session().await.map_err(WriteError::Session)?;
    let id = Uuid::new_v4().to_string();
    let stamp = revoke_at.naive_utc();
    let parameters: [&(dyn ToSql + Sync); 4] = [&id, &old_hash, &new_hash, &stamp];
    client
        .execute(UPSERT_DEPRECATED_SQL, &parameters)
        .await
        .map_err(|source| WriteError::Deprecated(backend(source)))?;
    Ok(())
}

// by the old hash, through the same statement B894's soft-budget write uses for a prepared patch
pub async fn update_token(
    store: &PostgresStore,
    old_hash: &str,
    data: &Row,
) -> Result<Option<Row>, WriteError> {
    let client = store.session().await.map_err(WriteError::Session)?;
    let statement = update_statement(data)?;
    let json = serde_json::to_string(&JsonData::Object(data.clone()))?;
    let stored = client
        .query_opt(statement.as_str(), &[&json, &old_hash])
        .await
        .map_err(|source| WriteError::Update(backend(source)))?;
    stored.as_ref().map(row_json).transpose()
}
fn row_json(row: &StoredRow) -> Result<Row, WriteError> {
    let text: String = row
        .try_get(0)
        .map_err(|source| WriteError::Update(backend(source)))?;
    match serde_json::from_str(&text)? {
        JsonData::Object(fields) => Ok(fields),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => Err(WriteError::Row),
    }
}
