use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::BudgetLimitEntry;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::user_management::fields::Fields;
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::key_persistence::input::{ArgsMap, GenerateKeyInput, QueryType, RequestType, TableName};

// SCIM provisions only the user row, even when the gateway normally creates a key.
const USER_INSERT: GenerateKeyInput = GenerateKeyInput {
    request_type: RequestType::User,
    table_name: Some(TableName::User),
    query_type: QueryType::InsertData,
    user_id: None,
    user_email: None,
    user_alias: None,
    user_role: None,
    team_id: None,
    agent_id: None,
    sso_user_id: None,
    send_invite_email: None,
    object_permission_id: None,
    duration: None,
    models: Vec::new(),
    aliases: ArgsMap(Some(Fields::new())),
    config: ArgsMap(Some(Fields::new())),
    metadata: ArgsMap(Some(Fields::new())),
    permissions: ArgsMap(Some(Fields::new())),
    model_max_budget: ArgsMap(Some(Fields::new())),
    spend: Decimal::ZERO,
    max_budget: None,
    blocked: None,
    budget_duration: None,
    budget_limits: None,
    max_parallel_requests: None,
    tpm_limit: None,
    rpm_limit: None,
    tpd_limit: None,
    model_rpm_limit: None,
    model_tpm_limit: None,
    mcp_rpm_limit: None,
    tag_rpm_limit: None,
    guardrails: None,
    policies: None,
    prompts: None,
    allowed_cache_controls: Vec::new(),
    budget_fallbacks: None,
    key_max_budget: None,
    key_budget_duration: None,
    budget_id: None,
    soft_budget: None,
    token: None,
    key: None,
    key_alias: None,
    key_type: None,
    update_key_values: None,
    teams: None,
    organization_id: None,
    project_id: None,
    created_by: None,
    updated_by: None,
    allowed_routes: Vec::new(),
    object_permission: None,
    auto_rotate: None,
    rotation_interval: None,
    router_settings: None,
    access_group_ids: None,
};

#[derive(Deserialize)]
pub(super) struct Placeholder {
    user_id: String,
    user_email: String,
    user_alias: Option<String>,
    user_role: Option<String>,
    sso_user_id: Option<String>,
    send_invite_email: Option<bool>,
    object_permission_id: Option<String>,
    team_id: Option<String>,
    agent_id: Option<String>,
    key_alias: Option<String>,
    duration: Option<String>,
    models: Option<Vec<String>>,
    spend: Option<Amount>,
    max_budget: Option<Amount>,
    budget_duration: Option<String>,
    budget_limits: Option<Vec<BudgetLimitEntry>>,
    tpm_limit: Option<i64>,
    rpm_limit: Option<i64>,
    max_parallel_requests: Option<i64>,
    blocked: Option<bool>,
    aliases: Option<Fields>,
    config: Option<Fields>,
    permissions: Option<Fields>,
    metadata: Option<Fields>,
    model_max_budget: Option<Fields>,
    model_rpm_limit: Option<Fields>,
    model_tpm_limit: Option<Fields>,
    mcp_rpm_limit: Option<BTreeMap<String, i64>>,
    tag_rpm_limit: Option<BTreeMap<String, i64>>,
    guardrails: Option<Vec<String>>,
    policies: Option<Vec<String>>,
    prompts: Option<Vec<String>>,
    budget_fallbacks: Option<BTreeMap<String, Vec<String>>>,
    allowed_cache_controls: Option<Vec<JsonData>>,
}

impl From<Placeholder> for GenerateKeyInput {
    fn from(user: Placeholder) -> Self {
        let mut input = USER_INSERT;
        input.user_id = Some(user.user_id);
        input.user_email = Some(user.user_email);
        input.user_alias = user.user_alias;
        input.user_role = user.user_role;
        input.sso_user_id = user.sso_user_id;
        input.send_invite_email = user.send_invite_email;
        input.object_permission_id = user.object_permission_id;
        input.team_id = user.team_id;
        input.agent_id = user.agent_id;
        input.key_alias = user.key_alias;
        input.duration = user.duration;
        input.models = user.models.unwrap_or_default();
        input.spend = user.spend.map_or(Decimal::ZERO, |amount| amount.0);
        input.max_budget = user.max_budget.map(|amount| amount.0);
        input.budget_duration = user.budget_duration;
        input.budget_limits = user.budget_limits;
        input.tpm_limit = user.tpm_limit;
        input.rpm_limit = user.rpm_limit;
        input.max_parallel_requests = user.max_parallel_requests;
        input.blocked = user.blocked;
        input.aliases = ArgsMap(Some(user.aliases.unwrap_or_default()));
        input.config = ArgsMap(Some(user.config.unwrap_or_default()));
        input.permissions = ArgsMap(Some(user.permissions.unwrap_or_default()));
        input.metadata = ArgsMap(Some(user.metadata.unwrap_or_default()));
        input.model_max_budget = ArgsMap(Some(user.model_max_budget.unwrap_or_default()));
        input.model_rpm_limit = user.model_rpm_limit;
        input.model_tpm_limit = user.model_tpm_limit;
        input.mcp_rpm_limit = user.mcp_rpm_limit;
        input.tag_rpm_limit = user.tag_rpm_limit;
        input.guardrails = user.guardrails;
        input.policies = user.policies;
        input.prompts = user.prompts;
        input.budget_fallbacks = user.budget_fallbacks;
        input.allowed_cache_controls = user.allowed_cache_controls.unwrap_or_default();
        input
    }
}
