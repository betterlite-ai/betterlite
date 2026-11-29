use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::BudgetLimitEntry;
use rust_decimal::Decimal;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestType {
    User,
    #[default]
    Key,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueryType {
    #[default]
    InsertData,
    UpdateData,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableName {
    Key,
    User,
}

// A mapping argument: the source's default is an empty dict, while an explicit None is stored as the text "null".
#[derive(Debug, Clone)]
pub struct ArgsMap<T>(pub Option<BTreeMap<String, T>>);

impl<T> Default for ArgsMap<T> {
    fn default() -> Self {
        Self(Some(BTreeMap::new()))
    }
}

// The arguments of LiteLLM's generate_key_helper_fn, with the unused ones kept so callers cannot smuggle them in.
// No Debug: the plaintext token and custom key would print.
#[derive(Clone, Default)]
pub struct GenerateKeyInput {
    pub request_type: RequestType,
    pub duration: Option<String>,
    pub models: Vec<String>,
    pub aliases: ArgsMap<JsonData>,
    pub config: ArgsMap<JsonData>,
    pub spend: Decimal,
    pub key_max_budget: Option<Decimal>,
    pub key_budget_duration: Option<String>,
    pub budget_id: Option<String>,
    pub soft_budget: Option<Decimal>,
    pub max_budget: Option<Decimal>,
    pub blocked: Option<bool>,
    pub budget_duration: Option<String>,
    pub token: Option<String>,
    pub key: Option<String>,
    pub user_id: Option<String>,
    pub user_alias: Option<String>,
    pub team_id: Option<String>,
    pub agent_id: Option<String>,
    pub user_email: Option<String>,
    pub user_role: Option<String>,
    pub max_parallel_requests: Option<i64>,
    pub metadata: ArgsMap<JsonData>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub tpd_limit: Option<i64>,
    pub query_type: QueryType,
    pub update_key_values: Option<BTreeMap<String, JsonData>>,
    pub key_alias: Option<String>,
    pub allowed_cache_controls: Vec<JsonData>,
    pub permissions: ArgsMap<JsonData>,
    pub model_max_budget: ArgsMap<JsonData>,
    pub budget_fallbacks: Option<BTreeMap<String, Vec<String>>>,
    pub model_rpm_limit: Option<BTreeMap<String, JsonData>>,
    pub model_tpm_limit: Option<BTreeMap<String, JsonData>>,
    pub mcp_rpm_limit: Option<BTreeMap<String, i64>>,
    pub tag_rpm_limit: Option<BTreeMap<String, i64>>,
    pub guardrails: Option<Vec<String>>,
    pub policies: Option<Vec<String>>,
    pub prompts: Option<Vec<String>>,
    pub teams: Option<Vec<String>>,
    pub organization_id: Option<String>,
    pub project_id: Option<String>,
    pub table_name: Option<TableName>,
    pub send_invite_email: Option<bool>,
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
    pub allowed_routes: Vec<String>,
    pub key_type: Option<String>,
    pub sso_user_id: Option<String>,
    pub object_permission_id: Option<String>,
    pub object_permission: Option<BTreeMap<String, JsonData>>,
    pub auto_rotate: Option<bool>,
    pub rotation_interval: Option<String>,
    pub router_settings: Option<BTreeMap<String, JsonData>>,
    pub access_group_ids: Option<Vec<String>>,
    pub budget_limits: Option<Vec<BudgetLimitEntry>>,
}
