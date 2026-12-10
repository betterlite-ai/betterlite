use std::collections::BTreeMap;

use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::model_budget_values::budget_scope::BudgetScope;
use betterlite_auth::model_budget_values::spend_reads::SpendCache;
use betterlite_auth::model_budget_values::usage_report::build_model_max_budget_usage;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_base::team_access::access::is_team_admin;

use crate::proxy_request_contracts::user::info::UserInfoV2Response;
use crate::user_info::UserInfoRequest;
use crate::user_info::error::{DATABASE_NOT_CONNECTED_V2, UserInfoError};
use crate::user_info::metadata::{json_of, redact_scim_metadata};
use crate::user_info::source::UserInfoStore;

// user_info_v2: the database check comes first, then the id default, the access check and the projection
pub async fn user_info_v2<Store, Cache>(
    store: Option<&Store>,
    usage_cache: Option<&Cache>,
    runtime: BudgetRuntime<'_>,
    request: &UserInfoRequest,
) -> Result<UserInfoV2Response, UserInfoError>
where
    Store: UserInfoStore,
    Cache: SpendCache + Sync,
{
    let Some(store) = store else {
        return Err(UserInfoError::DatabaseNotConnectedV2(
            DATABASE_NOT_CONNECTED_V2,
        ));
    };
    let user_id = request
        .user_id
        .clone()
        .or_else(|| request.caller_id.clone());
    let Some(user_id) = user_id else {
        return Err(UserInfoError::UserIdRequired);
    };
    let Some(row) = target_row(store, request, &user_id).await? else {
        return Err(UserInfoError::UserNotFoundV2 { user_id });
    };
    let usage = build_model_max_budget_usage(
        BudgetScope::User,
        Some(row.user_id.as_str()),
        row.model_max_budget.0.as_ref().map(|payload| &payload.0),
        usage_cache,
        runtime,
    )
    .await
    .map_err(|error| UserInfoError::Usage(error.to_string()))?;
    let usage_payloads = usage
        .iter()
        .map(|(model, entry)| {
            let payload: Payload = json_of(entry)?;
            Ok((model.clone(), payload))
        })
        .collect::<Result<BTreeMap<String, Payload>, UserInfoError>>()?;
    Ok(UserInfoV2Response {
        user_id: row.user_id.clone(),
        user_email: row.user_email.clone(),
        user_alias: row.user_alias.clone(),
        user_role: row.user_role.clone(),
        spend: Amount(row.spend),
        max_budget: row.max_budget.map(Amount),
        models: model_names(&row)?,
        budget_duration: row.budget_duration.clone(),
        budget_reset_at: row.budget_reset_at,
        metadata: redact_scim_metadata(row.metadata.as_ref()),
        created_at: row.created_at,
        updated_at: row.updated_at,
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
    Store: UserInfoStore,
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
            | JsonData::Object(_) => Err(UserInfoError::Build(String::from(
                "the stored user models are not strings",
            ))),
        })
        .collect()
}
