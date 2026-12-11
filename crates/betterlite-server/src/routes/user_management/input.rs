use super::error::RouteError;
use crate::key_persistence::input::{ArgsMap, GenerateKeyInput, QueryType, RequestType, TableName};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::base::GenerateRequestBase;
use betterlite_server_base::key_fields::decode::decode_group;
use betterlite_server_management::user_management::fields::Fields;
use rust_decimal::Decimal;
use serde::Deserialize;

#[derive(Deserialize)]
struct Identity {
    user_email: Option<String>,
    user_alias: Option<String>,
    user_role: Option<String>,
    sso_user_id: Option<String>,
    send_invite_email: Option<bool>,
    object_permission_id: Option<String>,
    table_name: Option<String>,
}

pub(super) fn generate_input(fields: &Fields) -> Result<GenerateKeyInput, RouteError> {
    let base: GenerateRequestBase = decode_group(fields)?;
    let identity: Identity = decode_group(fields)?;
    Ok(GenerateKeyInput {
        request_type: RequestType::User,
        duration: base.duration.flatten(),
        models: models(base.models.flatten().unwrap_or_default())?,
        aliases: ArgsMap(base.aliases.flatten().map(|payload| payload.0)),
        config: ArgsMap(base.config.flatten().map(|payload| payload.0)),
        spend: base
            .spend
            .flatten()
            .map_or(Decimal::ZERO, |amount| amount.0),
        key_max_budget: None,
        key_budget_duration: None,
        budget_id: None,
        soft_budget: None,
        max_budget: base.max_budget.flatten().map(|amount| amount.0),
        blocked: base.blocked.flatten(),
        budget_duration: base.budget_duration.flatten(),
        token: None,
        key: None,
        user_id: base.user_id.flatten(),
        user_alias: identity.user_alias,
        team_id: base.team_id.flatten(),
        agent_id: base.agent_id.flatten(),
        user_email: identity.user_email,
        user_role: identity.user_role,
        max_parallel_requests: base.max_parallel_requests.flatten(),
        metadata: ArgsMap(base.metadata.flatten().map(|payload| payload.0)),
        tpm_limit: base.tpm_limit.flatten(),
        rpm_limit: base.rpm_limit.flatten(),
        tpd_limit: None,
        query_type: QueryType::InsertData,
        update_key_values: None,
        key_alias: base.key_alias.flatten(),
        allowed_cache_controls: base.allowed_cache_controls.flatten().unwrap_or_default(),
        permissions: ArgsMap(base.permissions.flatten().map(|payload| payload.0)),
        model_max_budget: ArgsMap(base.model_max_budget.flatten().map(|payload| payload.0)),
        budget_fallbacks: base.budget_fallbacks.flatten(),
        model_rpm_limit: base.model_rpm_limit.flatten().map(|payload| payload.0),
        model_tpm_limit: base.model_tpm_limit.flatten().map(|payload| payload.0),
        mcp_rpm_limit: base.mcp_rpm_limit.flatten(),
        tag_rpm_limit: base.tag_rpm_limit.flatten(),
        guardrails: base.guardrails.flatten(),
        policies: base.policies.flatten(),
        prompts: base.prompts.flatten(),
        teams: None,
        organization_id: None,
        project_id: None,
        table_name: match identity.table_name.as_deref() {
            None => None,
            Some("user") => Some(TableName::User),
            Some(_) => return Err(RouteError::InvalidTable),
        },
        send_invite_email: identity.send_invite_email,
        created_by: None,
        updated_by: None,
        allowed_routes: Vec::new(),
        key_type: None,
        sso_user_id: identity.sso_user_id,
        object_permission_id: identity.object_permission_id,
        object_permission: None,
        auto_rotate: None,
        rotation_interval: None,
        router_settings: None,
        access_group_ids: None,
        budget_limits: base.budget_limits.flatten(),
    })
}

fn models(values: Vec<JsonData>) -> Result<Vec<String>, RouteError> {
    values
        .into_iter()
        .map(|value| match value {
            JsonData::String(model) => Ok(model),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => Err(RouteError::InvalidModel),
        })
        .collect()
}
