use std::collections::BTreeMap;

use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::Payload;
use betterlite_db::team_rows::member::BudgetLimitEntry;
use betterlite_server_base::key_fields::values::Amount;
use rust_decimal::Decimal;
use serde::Deserialize;

// the /user/new body after defaults and object permission were applied; extras are ignored
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct UserRow {
    pub user_id: String,
    #[serde(default)]
    pub user_email: Option<String>,
    #[serde(default)]
    pub user_alias: Option<String>,
    #[serde(default)]
    pub user_role: Option<UserRole>,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub max_budget: Option<Amount>,
    #[serde(default = "default_spend")]
    pub spend: Option<Amount>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub metadata: Option<Payload>,
    #[serde(default)]
    pub max_parallel_requests: Option<i64>,
    #[serde(default)]
    pub tpm_limit: Option<i64>,
    #[serde(default)]
    pub rpm_limit: Option<i64>,
    #[serde(default)]
    pub budget_duration: Option<String>,
    #[serde(default)]
    pub allowed_cache_controls: Option<Vec<String>>,
    #[serde(default)]
    pub sso_user_id: Option<String>,
    #[serde(default)]
    pub object_permission_id: Option<String>,
    #[serde(default)]
    pub model_max_budget: Option<Payload>,
    #[serde(default)]
    pub model_rpm_limit: Option<Payload>,
    #[serde(default)]
    pub model_tpm_limit: Option<Payload>,
    #[serde(default)]
    pub mcp_rpm_limit: Option<BTreeMap<String, i64>>,
    #[serde(default)]
    pub tag_rpm_limit: Option<BTreeMap<String, i64>>,
    #[serde(default)]
    pub guardrails: Option<Vec<String>>,
    #[serde(default)]
    pub policies: Option<Vec<String>>,
    #[serde(default)]
    pub prompts: Option<Vec<String>>,
    #[serde(default)]
    pub duration: Option<String>,
    #[serde(default)]
    pub key_alias: Option<String>,
    #[serde(default)]
    pub aliases: Option<Payload>,
    #[serde(default)]
    pub config: Option<Payload>,
    #[serde(default)]
    pub permissions: Option<Payload>,
    #[serde(default)]
    pub blocked: Option<bool>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub budget_fallbacks: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default)]
    pub budget_limits: Option<Vec<BudgetLimitEntry>>,
    #[serde(default)]
    pub organizations: Option<Vec<String>>,
}

impl UserRow {
    pub fn from_value(value: &JsonValue) -> Result<Self, RowError> {
        serde_json::from_value(value.clone()).map_err(RowError::Invalid)
    }
}

fn default_spend() -> Option<Amount> {
    Some(Amount(Decimal::ZERO))
}

#[derive(Debug, thiserror::Error)]
pub enum RowError {
    #[error("the user row did not validate")]
    Invalid(#[source] serde_json::Error),
}
