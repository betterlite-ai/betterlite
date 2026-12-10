use std::collections::BTreeMap;
use std::convert::Infallible;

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
use crate::user_info::error::{DATABASE_NOT_CONNECTED_V1, UserInfoBuildError, UserInfoError};
use crate::user_info::keys::{KeyOptions, process_keys};
use crate::user_info::metadata::{json_of, redact_scim_metadata};
use crate::user_info::source::UserInfoStore;
use crate::user_info::teams::{MergedTeams, TeamEntry, UserInfoTeamList, merge_teams};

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
    Store: UserInfoStore + ?Sized,
    Service: UserInfoTeamList,
    Cache: SpendCache<Error = Infallible> + Sync,
{
    enforce_user_info_access(request.user_id.as_deref(), request)?;
    let db = store.ok_or(UserInfoError::DatabaseNotConnectedV1(
        DATABASE_NOT_CONNECTED_V1,
    ))?;
    if request.user_id.is_none() && request.admin_view {
        return proxy_admin_info(db, request).await;
    }
    let caller = request.caller_id.clone();
    let resolved = request.user_id.clone().or(caller);
    let user_info = match resolved.as_deref() {
        Some(target) => db.user(target).await?,
        None => None,
    };
    let Some(row) = user_info else {
        return Err(UserInfoError::UserNotFound {
            user_id: resolved.clone().unwrap_or_else(|| String::from("None")),
        });
    };
    let user_id = resolved.unwrap_or_default();
    let merged = merge_teams(
        service,
        db,
        Some(&user_id),
        &row.teams,
        request.caller_id.as_deref(),
    )
    .await?;
    let keys = db.keys(&user_id).await?;
    let usage = user_model_budget_usage(&row, &user_id, usage_cache, runtime).await?;
    let options = KeyOptions {
        master_key_hash: request.master_key_hash.as_deref(),
        disable_master_key_return: request.disable_master_key_return,
    };
    build_user_info_response(Some(&row), Some(&keys), merged, &usage, &options)
}

// both endpoints read the same per-user usage report through the limiter's dual cache
pub(crate) async fn user_model_budget_usage<Cache>(
    row: &LiteLLMUserTable,
    entity_id: &str,
    usage_cache: Option<&Cache>,
    runtime: BudgetRuntime<'_>,
) -> Result<BTreeMap<String, ModelBudgetUsage>, UserInfoError>
where
    Cache: SpendCache<Error = Infallible> + Sync,
{
    build_model_max_budget_usage(
        BudgetScope::User,
        Some(entity_id),
        row.model_max_budget.0.as_ref().map(|payload| &payload.0),
        usage_cache,
        runtime,
    )
    .await
    .map_err(UserInfoError::Usage)
}

// _build_user_info_response: strip the password, redact the directory metadata, add the usage report
pub fn build_user_info_response(
    user_info: Option<&LiteLLMUserTable>,
    keys: Option<&[LiteLLMVerificationToken]>,
    merged: MergedTeams,
    usage: &BTreeMap<String, ModelBudgetUsage>,
    options: &KeyOptions<'_>,
) -> Result<UserInfoResponse, UserInfoError> {
    let user_id = user_info.map(|row| row.user_id.clone());
    let user_payload = match (user_info, keys) {
        (Some(row), _) => {
            let payload = json_of(row)?;
            Some(enriched_user_payload(
                payload,
                row.metadata.as_ref(),
                usage,
            )?)
        }
        (None, Some(rows)) => {
            let spend = rows.iter().map(|key| key.spend).sum::<Decimal>();
            let payload = json_of(&SynthesizedSpend { spend })?;
            Some(enriched_user_payload(payload, None, usage)?)
        }
        (None, None) => None,
    };
    let returned_keys = process_keys(keys, merged.first_list.as_deref(), options)?;
    let mut entries = merged.entries;
    // Python's stable sort on team_alias or the empty string, which also settles appended rows.
    entries.sort_by(|left, right| left.team_alias().cmp(right.team_alias()));
    let teams = entries
        .iter()
        .map(TeamEntry::to_json)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(UserInfoResponse {
        user_id,
        user_info: user_payload,
        keys: returned_keys,
        teams,
    })
}

// The common tail of both user payloads: redacted metadata (absent stays null) and the usage report.
fn enriched_user_payload(
    mut payload: Payload,
    metadata: Option<&Payload>,
    usage: &BTreeMap<String, ModelBudgetUsage>,
) -> Result<Payload, UserInfoError> {
    let redacted = redact_scim_metadata(metadata);
    payload
        .0
        .insert(String::from("metadata"), json_of(&redacted)?);
    payload
        .0
        .insert(String::from("model_max_budget_usage"), json_of(usage)?);
    Ok(payload)
}
