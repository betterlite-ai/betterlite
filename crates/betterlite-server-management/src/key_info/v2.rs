use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use secrecy::ExposeSecret as _;
use serde::Serialize;

use crate::proxy_request_contracts::key::KeyRequest;

use super::access::can_user_query_key_info;
use super::info::{KeyInfoContext, KeyInfoError, KeyInfoResponse, decode_live};
use super::source::{KeyInfoRow, KeyInfoSource};
use super::spend::KeySpend;
use super::usage::{attach_budget_limits_usage, attach_model_max_budget_usage};

pub const MALFORMED_REQUEST: &str = "Malformed request. No keys passed in.";

// info_key_fn_v2's missing-body answer, which the route's except block turns into this 422 identity
#[must_use]
pub fn malformed_request_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from(MALFORMED_REQUEST),
        error_type: String::from("internal_server_error"),
        param: None,
        code: ExceptionCode::Status(422),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// info_key_fn_v2: resolve aliases to tokens, run no query for an empty list, and drop inaccessible rows
pub async fn info_v2<S, W>(
    source: &S,
    spend: &W,
    caller: &UserAPIKeyAuth,
    request: &KeyRequest,
    context: &KeyInfoContext<'_>,
) -> Result<KeyInfoResponse, KeyInfoError>
where
    S: KeyInfoSource,
    W: KeySpend,
{
    let (key, hashed_tokens) = requested_tokens(source, request).await?;
    if hashed_tokens.is_empty() {
        return Ok(KeyInfoResponse {
            key,
            info: JsonData::Array(Vec::new()),
        });
    }
    let rows = source.find_by_tokens(&hashed_tokens).await?;
    if rows.is_empty() {
        return Ok(KeyInfoResponse {
            key,
            info: JsonData::Array(Vec::new()),
        });
    }
    let mut projected = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(value) = project_row(spend, caller, row, context).await? {
            projected.push(value);
        }
    }
    Ok(KeyInfoResponse {
        key,
        info: JsonData::Array(projected),
    })
}

// the request's keys plus the tokens behind its aliases, with the key field echoed as sent
async fn requested_tokens<S>(
    source: &S,
    request: &KeyRequest,
) -> Result<(JsonData, Vec<String>), KeyInfoError>
where
    S: KeyInfoSource,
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
    // get_data's find_all hashes the sk- tokens in its list and leaves stored hashes alone
    let hashed_tokens = tokens
        .iter()
        .map(|token| hash_token_if_needed(token))
        .collect();
    Ok((key_echo(request), hashed_tokens))
}

fn key_echo(request: &KeyRequest) -> JsonData {
    request.keys.clone().map_or(JsonData::Null, |keys| {
        JsonData::Array(keys.into_iter().map(JsonData::String).collect())
    })
}

// one row's projection: the typed dump, the token stripped, and the usage fields the route attaches
async fn project_row<W>(
    spend: &W,
    caller: &UserAPIKeyAuth,
    row: KeyInfoRow,
    context: &KeyInfoContext<'_>,
) -> Result<Option<JsonData>, KeyInfoError>
where
    W: KeySpend,
{
    let token = decode_live(row.clone())?;
    let access_key = token
        .token
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned());
    let access = can_user_query_key_info(caller, access_key.as_deref(), &token, context.teams)
        .await
        .map_err(KeyInfoError::Teams)?;
    if !access {
        return Ok(None);
    }
    let mut value = dump_or_row(&token, row);
    let _ = value.remove("token");
    attach_model_max_budget_usage(spend, &mut value, access_key.as_deref()).await?;
    if let Some(hash) = access_key.as_deref() {
        attach_budget_limits_usage(spend, &mut value, hash, context).await?;
    }
    Ok(Some(JsonData::Object(value)))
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
