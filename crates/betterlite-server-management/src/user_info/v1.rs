use std::collections::BTreeMap;

use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::model_budget_values::budget_scope::BudgetScope;
use betterlite_auth::model_budget_values::spend_reads::SpendCache;
use betterlite_auth::model_budget_values::usage_report::{
    ModelBudgetUsage, build_model_max_budget_usage,
};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::proxy_request_contracts::user::info::UserInfoResponse;
use crate::user_info::UserInfoRequest;
use crate::user_info::admin::proxy_admin_info;
use crate::user_info::enforce_user_info_access;
use crate::user_info::error::{DATABASE_NOT_CONNECTED_V1, UserInfoError};
use crate::user_info::keys::{KeyOptions, process_keys};
use crate::user_info::metadata::{json_of, redact_scim_metadata};
use crate::user_info::source::UserInfoStore;
use crate::user_info::teams::{MergedTeams, UserInfoTeamList, merge_teams};

#[derive(Serialize)]
struct SynthesizedSpend {
    #[serde(serialize_with = "rust_decimal::serde::float::serialize")]
    spend: Decimal,
}

// user_info: normalize and enforce, then the admin projection, the self row, its teams and keys
pub async fn user_info<Store, Service, Cache>(
    store: Option<&Store>,
    service: &Service,
    usage_cache: Option<&Cache>,
    runtime: BudgetRuntime<'_>,
    request: &UserInfoRequest,
) -> Result<UserInfoResponse, UserInfoError>
where
    Store: UserInfoStore,
    Service: UserInfoTeamList,
    Cache: SpendCache + Sync,
{
    enforce_user_info_access(request.user_id.as_deref(), request)?;
    let Some(store) = store else {
        return Err(UserInfoError::DatabaseNotConnectedV1(
            DATABASE_NOT_CONNECTED_V1,
        ));
    };
    if request.user_id.is_none() && request.admin_view {
        return proxy_admin_info(store, request).await;
    }
    let resolved = request
        .user_id
        .clone()
        .or_else(|| request.caller_id.clone());
    let user_info = match resolved.as_deref() {
        Some(user_id) => store.user(user_id).await?,
        None => None,
    };
    let Some(user_info) = user_info else {
        return Err(UserInfoError::UserNotFound {
            user_id: resolved.clone().unwrap_or_else(|| String::from("None")),
        });
    };
    let user_id = resolved.unwrap_or_default();
    let merged = merge_teams(
        service,
        store,
        Some(&user_id),
        &user_info.teams,
        request.caller_id.as_deref(),
    )
    .await?;
    let keys = store.keys(&user_id).await?;
    let usage = build_model_max_budget_usage(
        BudgetScope::User,
        Some(&user_id),
        user_info
            .model_max_budget
            .0
            .as_ref()
            .map(|payload| &payload.0),
        usage_cache,
        runtime,
    )
    .await
    .map_err(|error| UserInfoError::Usage(error.to_string()))?;
    build_user_info_response(
        Some(&user_info),
        Some(&keys),
        merged,
        usage,
        &request.key_options(),
    )
}

// _build_user_info_response: strip the password, redact the directory metadata, add the usage report
pub fn build_user_info_response(
    user_info: Option<&LiteLLMUserTable>,
    keys: Option<&[LiteLLMVerificationToken]>,
    merged: MergedTeams,
    usage: BTreeMap<String, ModelBudgetUsage>,
    options: &KeyOptions<'_>,
) -> Result<UserInfoResponse, UserInfoError> {
    let user_id = user_info.map(|row| row.user_id.clone());
    let user_payload = match (user_info, keys) {
        (Some(row), _) => Some(user_payload(row, &usage)?),
        (None, Some(rows)) => {
            let spend = rows.iter().map(|key| key.spend).sum::<Decimal>();
            Some(json_of(&SynthesizedSpend { spend })?)
        }
        (None, None) => None,
    };
    let returned_keys = process_keys(keys, merged.first_list.as_deref(), options)?;
    let mut entries = merged.entries;
    // Python's stable sort on team_alias or the empty string, which also settles appended rows.
    entries.sort_by(|left, right| left.team_alias().cmp(right.team_alias()));
    let teams = entries
        .iter()
        .map(|entry| entry.to_json())
        .collect::<Result<Vec<_>, _>>()?;
    Ok(UserInfoResponse {
        user_id,
        user_info: user_payload,
        keys: returned_keys,
        teams,
    })
}

fn user_payload(
    row: &LiteLLMUserTable,
    usage: &BTreeMap<String, ModelBudgetUsage>,
) -> Result<Payload, UserInfoError> {
    let mut payload: Payload = json_of(row)?;
    let redacted = redact_scim_metadata(row.metadata.as_ref());
    payload
        .0
        .insert(String::from("metadata"), json_of(&redacted)?);
    payload
        .0
        .insert(String::from("model_max_budget_usage"), json_of(usage)?);
    Ok(payload)
}
