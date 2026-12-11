use super::error::RouteError;
use crate::key_persistence::input::{ArgsMap, GenerateKeyInput, RequestType, TableName};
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
    let mut input = GenerateKeyInput {
        request_type: RequestType::User,
        table_name: match identity.table_name.as_deref() {
            None => None,
            Some("user") => Some(TableName::User),
            Some(_) => return Err(RouteError::InvalidTable),
        },
        user_email: identity.user_email,
        user_alias: identity.user_alias,
        user_role: identity.user_role,
        sso_user_id: identity.sso_user_id,
        send_invite_email: identity.send_invite_email,
        object_permission_id: identity.object_permission_id,
        ..GenerateKeyInput::default()
    };
    fill_base(&mut input, base)?;
    Ok(input)
}

fn fill_base(
    input: &mut GenerateKeyInput,
    mut base: GenerateRequestBase,
) -> Result<(), RouteError> {
    input.duration = base.duration.take().flatten();
    input.user_id = base.user_id.take().flatten();
    input.team_id = base.team_id.take().flatten();
    input.agent_id = base.agent_id.take().flatten();
    input.key_alias = base.key_alias.take().flatten();
    input.spend = base
        .spend
        .take()
        .flatten()
        .map_or(Decimal::ZERO, |amount| amount.0);
    input.max_budget = base.max_budget.take().flatten().map(|amount| amount.0);
    input.budget_duration = base.budget_duration.take().flatten();
    input.max_parallel_requests = base.max_parallel_requests.take().flatten();
    input.tpm_limit = base.tpm_limit.take().flatten();
    input.rpm_limit = base.rpm_limit.take().flatten();
    input.blocked = base.blocked.take().flatten();
    input.budget_limits = base.budget_limits.take().flatten();
    input.models = base
        .models
        .take()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .map(|value| match value {
            JsonData::String(model) => Ok(model),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => Err(RouteError::InvalidModel),
        })
        .collect::<Result<Vec<_>, _>>()?;
    fill_options(input, base);
    Ok(())
}

fn fill_options(input: &mut GenerateKeyInput, base: GenerateRequestBase) {
    input.aliases = ArgsMap(base.aliases.flatten().map(|payload| payload.0));
    input.config = ArgsMap(base.config.flatten().map(|payload| payload.0));
    input.metadata = ArgsMap(base.metadata.flatten().map(|payload| payload.0));
    input.permissions = ArgsMap(base.permissions.flatten().map(|payload| payload.0));
    input.model_max_budget = ArgsMap(base.model_max_budget.flatten().map(|payload| payload.0));
    input.model_rpm_limit = base.model_rpm_limit.flatten().map(|payload| payload.0);
    input.model_tpm_limit = base.model_tpm_limit.flatten().map(|payload| payload.0);
    input.mcp_rpm_limit = base.mcp_rpm_limit.flatten();
    input.tag_rpm_limit = base.tag_rpm_limit.flatten();
    input.guardrails = base.guardrails.flatten();
    input.policies = base.policies.flatten();
    input.prompts = base.prompts.flatten();
    input.budget_fallbacks = base.budget_fallbacks.flatten();
    input.allowed_cache_controls = base.allowed_cache_controls.flatten().unwrap_or_default();
}
