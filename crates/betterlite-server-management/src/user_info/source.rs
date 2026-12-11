use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::table_ops::TableOpsError;
use betterlite_db::table_ops::rows::{RowDecoder as _, RowError};
use betterlite_db::team_rows::team::LiteLLMTeamTable;

pub mod postgres;

#[derive(Debug, thiserror::Error)]
pub enum UserInfoStoreError {
    #[error(transparent)]
    Users(#[from] TableOpsError<Infallible>),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Row(#[from] RowError),
    #[error("a stored row cannot be decoded")]
    Decode(#[from] serde_json::Error),
    #[error("the admin projection returned no rows")]
    AdminRowsMissing,
    #[error("the admin projection row is not an object")]
    AdminRowNotObject,
    #[error("the admin projection field {0} is not a list")]
    AdminFieldNotList(&'static str),
    #[error("the admin projection team is not an object")]
    AdminTeamNotObject,
    #[error("the admin projection key is not an object")]
    AdminKeyNotObject,
}

#[derive(Debug, Clone, Default)]
pub struct AdminRows {
    pub teams: Vec<LiteLLMTeamTable>,
    pub keys: Vec<LiteLLMVerificationToken>,
}

// _fetch_admin_teams_and_keys_rows: one query_raw row carrying both json_agg columns
pub fn decode_admin_rows(value: &JsonData) -> Result<AdminRows, UserInfoStoreError> {
    let JsonData::Array(rows) = value else {
        return Err(UserInfoStoreError::AdminRowsMissing);
    };
    let Some(JsonData::Object(fields)) = rows.first() else {
        return Err(UserInfoStoreError::AdminRowNotObject);
    };
    let empty = JsonData::Null;
    let teams = decode_list(fields.get("teams").unwrap_or(&empty), "teams", decode_team)?;
    let keys = decode_list(fields.get("keys").unwrap_or(&empty), "keys", decode_key)?;
    Ok(AdminRows { teams, keys })
}

fn decode_list<T>(
    value: &JsonData,
    field: &'static str,
    decode: fn(&JsonData) -> Result<T, UserInfoStoreError>,
) -> Result<Vec<T>, UserInfoStoreError> {
    match value {
        JsonData::Null => Ok(Vec::new()),
        JsonData::Array(items) => items.iter().map(decode).collect(),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Object(_) => {
            Err(UserInfoStoreError::AdminFieldNotList(field))
        }
    }
}

fn decode_team(value: &JsonData) -> Result<LiteLLMTeamTable, UserInfoStoreError> {
    let JsonData::Object(_) = value else {
        return Err(UserInfoStoreError::AdminTeamNotObject);
    };
    let text = serde_json::to_string(value)?;
    Ok(LiteLLMTeamTable::decode_row(&text)?)
}

// the admin query returns a null models column for a key row that never set one
fn decode_key(value: &JsonData) -> Result<LiteLLMVerificationToken, UserInfoStoreError> {
    let JsonData::Object(fields) = value else {
        return Err(UserInfoStoreError::AdminKeyNotObject);
    };
    let mut patched = fields.clone();
    if matches!(patched.get("models"), Some(JsonData::Null)) {
        patched.insert(String::from("models"), JsonData::Array(Vec::new()));
    }
    let text = serde_json::to_string(&JsonData::Object(patched))?;
    Ok(LiteLLMVerificationToken::decode_row(&text)?)
}

// The reads the two projections perform, in the order their handlers make them.
#[async_trait]
pub trait UserInfoStore: Send + Sync {
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError>;
    async fn user_with_object_permission(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError>;
    async fn keys(
        &self,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UserInfoStoreError>;
    async fn teams(&self, team_ids: &[String])
    -> Result<Vec<LiteLLMTeamTable>, UserInfoStoreError>;
    async fn admin_rows(&self) -> Result<AdminRows, UserInfoStoreError>;
}
