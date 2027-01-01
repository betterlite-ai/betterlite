use std::collections::BTreeMap;
use std::convert::Infallible;

use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::model_budget_values::spend_reads::SpendCache;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_base::team_access::access::is_team_admin;

use crate::proxy_request_contracts::user::info::UserInfoV2Response;
use crate::user_info::UserInfoRequest;
use crate::user_info::error::{DATABASE_NOT_CONNECTED_V2, UserInfoBuildError, UserInfoError};
use crate::user_info::metadata::{json_of, redact_scim_metadata};
use crate::user_info::source::UserInfoStore;
use crate::user_info::v1::user_model_budget_usage;

// user_info_v2: the database check comes first, then the id default, the access check and the projection
pub async fn user_info_v2<Store, Cache>(
    store: Option<&Store>,
    usage_cache: Option<&Cache>,
    runtime: BudgetRuntime<'_>,
    request: &UserInfoRequest,
) -> Result<UserInfoV2Response, UserInfoError>
where
    Store: UserInfoStore + ?Sized,
    Cache: SpendCache<Error = Infallible> + Sync,
{
    let db = store.ok_or(UserInfoError::DatabaseNotConnectedV2(
        DATABASE_NOT_CONNECTED_V2,
    ))?;
    let caller = request.caller_id.clone();
    let Some(user_id) = request.user_id.clone().or(caller) else {
        return Err(UserInfoError::UserIdRequired);
    };
    let Some(row) = target_row(db, request, &user_id).await? else {
        return Err(UserInfoError::UserNotFoundV2 { user_id });
    };
    let usage = user_model_budget_usage(&row, row.user_id.as_str(), usage_cache, runtime).await?;
    let usage_payloads = usage
        .iter()
        .map(|(model, entry)| {
            let payload: Payload = json_of(entry)?;
            Ok((model.clone(), payload))
        })
        .collect::<Result<BTreeMap<String, Payload>, UserInfoError>>()?;
    // Prisma treats timezone-free user columns as UTC.
    let utc = |time: Timestamp| Timestamp::Aware(time.utc().fixed_offset());
    Ok(UserInfoV2Response {
        user_id: row.user_id.clone(),
        user_email: row.user_email.clone(),
        user_alias: row.user_alias.clone(),
        user_role: row.user_role.clone(),
        spend: Amount(row.spend),
        max_budget: row.max_budget.map(Amount),
        models: model_names(&row)?,
        budget_duration: row.budget_duration.clone(),
        budget_reset_at: row.budget_reset_at.map(utc),
        metadata: redact_scim_metadata(row.metadata.as_ref()),
        created_at: row.created_at.map(utc),
        updated_at: row.updated_at.map(utc),
        sso_user_id: row.sso_user_id.clone(),
        teams: row.teams.clone(),
        object_permission: row.object_permission.clone(),
        model_max_budget: row.model_max_budget.0.clone(),
        model_max_budget_usage: Some(usage_payloads),
    })
}

// _check_user_info_v2_access: admin-view and self read the target, a team admin reads it only once
async fn target_row<Store>(
    store: &Store,
    request: &UserInfoRequest,
    user_id: &str,
) -> Result<Option<LiteLLMUserTable>, UserInfoError>
where
    Store: UserInfoStore + ?Sized,
{
    if request.admin_view || request.caller_id.as_deref() == Some(user_id) {
        return Ok(store.user_with_object_permission(user_id).await?);
    }
    let Some(caller_id) = request.caller_id.as_deref() else {
        return Ok(None);
    };
    let Some(caller) = store.user(caller_id).await? else {
        return Ok(None);
    };
    if caller.teams.is_empty() {
        return Ok(None);
    }
    let Some(target) = store.user_with_object_permission(user_id).await? else {
        return Ok(None);
    };
    let teams = store.teams(&caller.teams).await?;
    let shared = teams.iter().any(|team| {
        is_team_admin(&request.team_caller, &team.fields.base)
            && target
                .teams
                .iter()
                .any(|team_id| team_id == &team.fields.base.team_id)
    });
    Ok(shared.then_some(target))
}

fn model_names(row: &LiteLLMUserTable) -> Result<Vec<String>, UserInfoError> {
    row.models
        .iter()
        .map(|model| match model {
            JsonData::String(name) => Ok(name.clone()),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => {
                Err(UserInfoError::Build(UserInfoBuildError::ModelsNotStrings))
            }
        })
        .collect()
}
