use std::collections::BTreeMap;

use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use chrono::{DateTime, Utc};
use secrecy::ExposeSecret as _;
use serde::Serialize;

use crate::proxy_request_contracts::key::KeyRequest;

use super::access::can_user_query_key_info;
use super::info::{KeyInfoError, KeyInfoResponse, decode_live, resolved_model_max_budget};
use super::source::KeyInfoSource;
use super::spend::KeySpend;
use super::usage::build_budget_limits_usage;

pub const MALFORMED_REQUEST: &str = "Malformed request. No keys passed in.";

// info_key_fn_v2's missing-body answer, which the route's except block turns into this 422 identity
#[must_use]
pub fn malformed_request_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from(MALFORMED_REQUEST),
        error_type: String::from("internal_server_error"),
        param: None,
        code: ExceptionCode::Status(422),
        ..ProxyExceptionInit::default()
    })
}

// info_key_fn_v2: resolve aliases to tokens, run no query for an empty list, and drop inaccessible rows
pub async fn info_v2<S, W>(
    source: &S,
    spend: &W,
    caller: &UserAPIKeyAuth,
    request: &KeyRequest,
    teams: &TeamLookup,
    now: DateTime<Utc>,
    durations: &(dyn DurationParser + Sync),
) -> Result<KeyInfoResponse, KeyInfoError>
where
    S: KeyInfoSource,
    W: KeySpend,
{
    let mut tokens = request.keys.clone().unwrap_or_default();
    if let Some(aliases) = &request.key_aliases
        && !aliases.is_empty()
    {
        for row in source.find_by_aliases(aliases).await? {
            let token = decode_live(row)?;
            if let Some(secret) = token.token.as_ref() {
                let text = secret.expose_secret().to_owned();
                if !text.is_empty() {
                    tokens.push(text);
                }
            }
        }
    }
    let key = request.keys.clone().map_or(JsonData::Null, |keys| {
        JsonData::Array(keys.into_iter().map(JsonData::String).collect())
    });
    // get_data's find_all hashes the sk- tokens in its list and leaves stored hashes alone
    let tokens: Vec<String> = tokens
        .iter()
        .map(|token| hash_token_if_needed(token))
        .collect();
    if tokens.is_empty() {
        return Ok(KeyInfoResponse {
            key,
            info: JsonData::Array(Vec::new()),
        });
    }
    let rows = source.find_by_tokens(&tokens).await?;
    if rows.is_empty() {
        return Ok(KeyInfoResponse {
            key,
            info: JsonData::Array(Vec::new()),
        });
    }
    let mut projected = Vec::with_capacity(rows.len());
    for row in rows {
        let token = decode_live(row.clone())?;
        let access_key = token
            .token
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned());
        let access = can_user_query_key_info(caller, access_key.as_deref(), &token, teams)
            .await
            .map_err(KeyInfoError::Teams)?;
        if !access {
            continue;
        }
        let mut value = dump_or_row(&token, row);
        let stored_hash = access_key;
        let _ = value.remove("token");
        let model_max_budget = resolved_model_max_budget(&value)?;
        if let (Some(budgets), Some(hash)) = (&model_max_budget, stored_hash.as_deref())
            && !budgets.is_empty()
        {
            let usage = spend.model_spend(hash, budgets).await?;
            let text = serde_json::to_string(&usage).map_err(KeyInfoError::Row)?;
            let usage_json = serde_json::from_str(&text).map_err(KeyInfoError::Row)?;
            value.insert(String::from("model_max_budget_usage"), usage_json);
        }
        if let Some(hash) = stored_hash.as_deref() {
            let limits = value.get("budget_limits");
            if let Some(usage) =
                build_budget_limits_usage(spend, limits, hash, now, durations).await?
            {
                value.insert(String::from("budget_limits_usage"), JsonData::Object(usage));
            }
        }
        projected.push(JsonData::Object(value));
    }
    Ok(KeyInfoResponse {
        key,
        info: JsonData::Array(projected),
    })
}

// k.model_dump(), falling back to k.dict() when the typed projection cannot be written
pub(super) fn dump_or_row<T>(
    token: &T,
    row: BTreeMap<String, JsonData>,
) -> BTreeMap<String, JsonData>
where
    T: Serialize,
{
    match typed_object(token) {
        Ok(fields) => fields,
        Err(_) => row,
    }
}

fn typed_object<T>(token: &T) -> Result<BTreeMap<String, JsonData>, KeyInfoError>
where
    T: Serialize,
{
    let text = serde_json::to_string(token).map_err(KeyInfoError::Row)?;
    let value: JsonData = serde_json::from_str(&text).map_err(KeyInfoError::Row)?;
    match value {
        JsonData::Object(fields) => Ok(fields),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => Err(KeyInfoError::RowObject),
    }
}
