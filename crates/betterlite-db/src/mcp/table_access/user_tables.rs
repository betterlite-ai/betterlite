use std::sync::Arc;

use betterlite_redis::config_sync::table_actions::TableActions as _;
use uuid::Uuid;

use crate::budget_permission_rows::JsonData;
use crate::mcp_stored_contracts::JsonValue;
use crate::postgres_store::session::PostgresStore;

use super::actions::user_credential_actions;
use super::rows::{CREDENTIAL_TABLE, ENV_VAR_TABLE, KeyValues, OAUTH_CLIENT_TABLE, RowFields};
use super::sql;
use super::store::McpTableStore;
use super::types::McpTableError;

// Prisma's find_unique over the user_id_server_id compound key
pub async fn db_find_user_credential_row(
    store: &McpTableStore<'_>,
    user_id: &str,
    server_id: &str,
) -> Result<Option<JsonData>, McpTableError> {
    let key = KeyValues::from([
        ("user_id", user_id.to_owned()),
        ("server_id", server_id.to_owned()),
    ]);
    Ok(db_find_user_credential_rows(store, Some(&key)).await?.pop())
}

// ast-grep-ignore: no-one-line-functions
pub async fn db_find_user_credential_rows(
    store: &McpTableStore<'_>,
    filter: Option<&KeyValues>,
) -> Result<Vec<JsonData>, McpTableError> {
    sql::select_keyed(store.reader(), &CREDENTIAL_TABLE, filter).await
}

// the create arm needs a fresh id; on conflict only credential_b64 and updated_at change
pub async fn db_upsert_user_credential_row(
    store: &McpTableStore<'_>,
    user_id: &str,
    server_id: &str,
    credential_b64: &str,
) -> Result<(), McpTableError> {
    let table = user_credential_actions(Some(store.client), Arc::clone(&store.publish))?;
    let id = Uuid::new_v4().to_string();
    let data = RowFields::texts(&[
        ("id", id.as_str()),
        ("user_id", user_id),
        ("server_id", server_id),
        ("credential_b64", credential_b64),
    ]);
    drop(table.upsert(KeyValues::new(), data).await?);
    Ok(())
}

// ast-grep-ignore: no-one-line-functions
pub async fn db_find_user_env_var_rows(
    store: &McpTableStore<'_>,
    filter: Option<&KeyValues>,
) -> Result<Vec<JsonData>, McpTableError> {
    sql::select_keyed(store.reader(), &ENV_VAR_TABLE, filter).await
}

// Mirrors LiteLLM's get_mcp_server_oauth_client_credentials: the stored DCR client blob of a server, or None
pub async fn db_find_dcr_client_blob(
    store: &PostgresStore,
    server_id: &str,
) -> Result<Option<JsonValue>, McpTableError> {
    let key = KeyValues::from([("server_id", server_id.to_owned())]);
    let row = sql::select_keyed(store, &OAUTH_CLIENT_TABLE, Some(&key))
        .await?
        .pop();
    let Some(JsonData::Object(mut fields)) = row else {
        return Ok(None);
    };
    let Some(credentials) = fields.remove("credentials") else {
        return Ok(None);
    };
    if credentials == JsonData::Null {
        return Ok(None);
    }
    let text = serde_json::to_string(&credentials).map_err(McpTableError::Json)?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(McpTableError::Json)
}
