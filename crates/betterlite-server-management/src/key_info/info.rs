use std::collections::BTreeMap;

use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::{DeletedVerificationToken, LiteLLMVerificationToken};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use betterlite_server_base::team_access::error::TeamAccessError;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};

use crate::key_query_plan::status::{KeyStatus, KeyStatusSource, StatusError, derive_key_status};

use super::access::can_user_query_key_info;
use super::deleted::find_deleted_key_info;
use super::source::{KeyInfoRow, KeyInfoSource, KeyInfoSourceError};
use super::spend::{KeySpend, KeySpendError};
use super::usage::{UsageError, build_budget_limits_usage};

// the UserAPIKeyAuth fields these routes read; the auth struct keeps them crate-private
#[derive(Deserialize)]
struct CallerFields {
    #[serde(default)]
    api_key: Option<SecretString>,
    #[serde(default)]
    user_role: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum KeyInfoError {
    #[error("Key not found in database")]
    NotFound,
    #[error("You are not allowed to access this key's info. Your role={role}")]
    Forbidden { role: String },
    #[error("a stored key row is not readable as the verification token model")]
    Row(#[source] serde_json::Error),
    #[error("a serialized key row is not a JSON object")]
    RowObject,
    #[error("model_max_budget is not a JSON object")]
    ModelBudgetType,
    #[error("the key's expiry is not a timestamp")]
    Status(#[source] StatusError),
    #[error("the key lookup failed")]
    Source(#[from] KeyInfoSourceError),
    #[error("the key usage could not be read")]
    Usage(#[from] UsageError),
    #[error("the spend counter read failed")]
    Spend(#[from] KeySpendError),
    #[error("the team access check failed")]
    Teams(#[source] TeamAccessError),
    #[error("the caller auth could not be read")]
    Caller(#[source] serde_json::Error),
    #[error("{message}")]
    Unavailable { message: String },
}

// both routes answer a key field plus the projected row or rows
#[derive(Debug, Serialize)]
pub struct KeyInfoResponse {
    pub key: JsonData,
    pub info: JsonData,
}

// the team lookup, request time and duration parser both projections read
pub struct KeyInfoContext<'lookup> {
    pub teams: &'lookup TeamLookup,
    pub now: DateTime<Utc>,
    pub durations: &'lookup (dyn DurationParser + Sync),
}

enum StoredKey {
    Live(LiteLLMVerificationToken),
    Archived(Box<DeletedVerificationToken>),
}

impl StoredKey {
    fn token(&self) -> &LiteLLMVerificationToken {
        match self {
            Self::Live(token) => token,
            Self::Archived(deleted) => &deleted.token,
        }
    }

    fn as_json(&self) -> Result<JsonData, KeyInfoError> {
        let text = match self {
            Self::Live(token) => serde_json::to_string(token),
            Self::Archived(deleted) => serde_json::to_string(deleted),
        }
        .map_err(KeyInfoError::Row)?;
        serde_json::from_str(&text).map_err(KeyInfoError::Row)
    }
}

// info_key_fn's missing-key answer, which handle_exception_on_proxy passes through unchanged
#[must_use]
pub fn not_found_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from("Key not found in database"),
        error_type: String::from("not_found_error"),
        param: Some(String::from("key")),
        code: ExceptionCode::Status(404),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// info_key_fn: live row, else the latest archive, then the caller-scoped projection
pub async fn info<S, W>(
    source: &S,
    spend: &W,
    caller: &UserAPIKeyAuth,
    query_key: Option<&str>,
    context: &KeyInfoContext<'_>,
) -> Result<KeyInfoResponse, KeyInfoError>
where
    S: KeyInfoSource,
    W: KeySpend,
{
    let fields = caller_fields(caller)?;
    let selected = selected_key(query_key, &fields);
    let stored = stored_key(source, selected.as_deref()).await?;
    let mut info = authorized_info(&stored, caller, selected.as_deref(), &fields, context).await?;
    let key_hash = token_hash(&stored);
    attach_model_max_budget_usage(spend, &mut info, key_hash.as_deref()).await?;
    attach_budget_limits_usage(
        spend,
        &mut info,
        key_hash.as_deref().unwrap_or("None"),
        context,
    )
    .await?;
    source.attach_object_permission(&mut info).await?;
    Ok(KeyInfoResponse {
        key: selected.map_or(JsonData::Null, JsonData::String),
        info: JsonData::Object(info),
    })
}

fn caller_fields(caller: &UserAPIKeyAuth) -> Result<CallerFields, KeyInfoError> {
    serde_json::to_value(caller)
        .and_then(serde_json::from_value::<CallerFields>)
        .map_err(KeyInfoError::Caller)
}

// key = key or user_api_key_dict.api_key; the query key echoes exactly as requested
fn selected_key(query_key: Option<&str>, fields: &CallerFields) -> Option<String> {
    match query_key {
        Some(key) if !key.is_empty() => Some(key.to_owned()),
        Some(_) | None => fields
            .api_key
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
    }
}

async fn stored_key<S>(source: &S, chosen: Option<&str>) -> Result<StoredKey, KeyInfoError>
where
    S: KeyInfoSource,
{
    let hashed_key = chosen.map(hash_token_if_needed);
    if let Some(hash) = hashed_key.as_deref()
        && let Some(row) = source.find_live(hash).await?
    {
        return Ok(StoredKey::Live(decode_live(row)?));
    }
    let deleted = find_deleted_key_info(source, hashed_key.as_deref())
        .await?
        .ok_or(KeyInfoError::NotFound)?;
    Ok(StoredKey::Archived(Box::new(deleted)))
}

async fn authorized_info(
    stored: &StoredKey,
    caller: &UserAPIKeyAuth,
    chosen: Option<&str>,
    fields: &CallerFields,
    context: &KeyInfoContext<'_>,
) -> Result<BTreeMap<String, JsonData>, KeyInfoError> {
    let access = can_user_query_key_info(caller, chosen, stored.token(), context.teams)
        .await
        .map_err(KeyInfoError::Teams)?;
    if !access {
        return Err(KeyInfoError::Forbidden {
            role: fields
                .user_role
                .clone()
                .unwrap_or_else(|| String::from("None")),
        });
    }
    let JsonData::Object(mut info) = stored.as_json()? else {
        return Err(KeyInfoError::RowObject);
    };
    let _ = info.remove("token");
    let status = if matches!(stored, StoredKey::Archived(_)) {
        String::from("deleted")
    } else {
        String::from(status_text(key_status(stored, context.now)?))
    };
    info.insert(String::from("status"), JsonData::String(status));
    Ok(info)
}

fn key_status(stored: &StoredKey, now: DateTime<Utc>) -> Result<KeyStatus, KeyInfoError> {
    derive_key_status(
        &KeyStatusSource {
            blocked: stored.token().blocked.as_ref().map(|flag| flag.0),
            expires: stored.token().expires.clone(),
        },
        now,
    )
    .map_err(KeyInfoError::Status)
}

fn token_hash(stored: &StoredKey) -> Option<String> {
    stored
        .token()
        .token
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned())
}

// the row's model_max_budget_usage, read when the row carries a budget and a token hash
pub(super) async fn attach_model_max_budget_usage<W>(
    spend: &W,
    info: &mut BTreeMap<String, JsonData>,
    api_key_hash: Option<&str>,
) -> Result<(), KeyInfoError>
where
    W: KeySpend,
{
    let model_max_budget = resolved_model_max_budget(info)?;
    if let (Some(budgets), Some(hash)) = (&model_max_budget, api_key_hash)
        && !budgets.is_empty()
    {
        let usage = spend.model_spend(hash, budgets).await?;
        let text = serde_json::to_string(&usage).map_err(KeyInfoError::Row)?;
        let usage_json = serde_json::from_str(&text).map_err(KeyInfoError::Row)?;
        info.insert(String::from("model_max_budget_usage"), usage_json);
    }
    Ok(())
}

// the row's budget_limits_usage, one counter read per stored window
pub(super) async fn attach_budget_limits_usage<W>(
    spend: &W,
    info: &mut BTreeMap<String, JsonData>,
    api_key_hash: &str,
    context: &KeyInfoContext<'_>,
) -> Result<(), KeyInfoError>
where
    W: KeySpend,
{
    let limits = info.get("budget_limits");
    if let Some(usage) =
        build_budget_limits_usage(spend, limits, api_key_hash, context.now, context.durations)
            .await?
    {
        info.insert(String::from("budget_limits_usage"), JsonData::Object(usage));
    }
    Ok(())
}

pub(super) fn decode_live(row: KeyInfoRow) -> Result<LiteLLMVerificationToken, KeyInfoError> {
    serde_json::from_str(&serde_json::to_string(&JsonData::Object(row)).map_err(KeyInfoError::Row)?)
        .map_err(KeyInfoError::Row)
}

// a truthy row model_max_budget wins; otherwise the included budget relation's value counts
pub(super) fn resolved_model_max_budget(
    info: &BTreeMap<String, JsonData>,
) -> Result<Option<BTreeMap<String, JsonData>>, KeyInfoError> {
    match info.get("model_max_budget") {
        Some(JsonData::Object(budgets)) if !budgets.is_empty() => Ok(Some(budgets.clone())),
        Some(JsonData::Object(_) | JsonData::Null) | None => match info.get("litellm_budget_table")
        {
            Some(JsonData::Object(table)) => match table.get("model_max_budget") {
                Some(JsonData::Object(budgets)) if !budgets.is_empty() => Ok(Some(budgets.clone())),
                Some(JsonData::Object(_) | JsonData::Null) | None => Ok(None),
                Some(
                    JsonData::Bool(_)
                    | JsonData::Number(_)
                    | JsonData::String(_)
                    | JsonData::Array(_),
                ) => Err(KeyInfoError::ModelBudgetType),
            },
            Some(
                JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::String(_)
                | JsonData::Array(_)
                | JsonData::Null,
            )
            | None => Ok(None),
        },
        Some(
            JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Array(_),
        ) => Err(KeyInfoError::ModelBudgetType),
    }
}

const fn status_text(status: KeyStatus) -> &'static str {
    match status {
        KeyStatus::Active => "active",
        KeyStatus::Expired => "expired",
        KeyStatus::Revoked => "revoked",
        KeyStatus::Deleted => "deleted",
    }
}
