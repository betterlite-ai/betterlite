use std::collections::BTreeMap;

use betterlite_db::identity_rows::Payload;
use betterlite_db::team_rows::member::BudgetLimitEntry;
use betterlite_server_base::key_fields::values::Amount;
use serde::Serialize;

use crate::bulk_user_write::user_row::UserRow;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyOperation {
    Key,
}

#[derive(Serialize)]
pub struct KeyInput<'row> {
    pub request_type: KeyOperation,
    pub table_name: KeyOperation,
    pub user_id: &'row str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team_id: Option<&'row str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<&'row str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<&'row str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_alias: Option<&'row str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<&'row [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aliases: Option<&'row Payload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<&'row Payload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<&'row Payload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<&'row bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spend: Option<&'row Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_fallbacks: Option<&'row BTreeMap<String, Vec<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_limits: Option<&'row [BudgetLimitEntry]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<&'row Payload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_parallel_requests: Option<&'row i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tpm_limit: Option<&'row i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpm_limit: Option<&'row i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_cache_controls: Option<&'row [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_max_budget: Option<&'row Payload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_rpm_limit: Option<&'row Payload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_tpm_limit: Option<&'row Payload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_rpm_limit: Option<&'row BTreeMap<String, i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag_rpm_limit: Option<&'row BTreeMap<String, i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guardrails: Option<&'row [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policies: Option<&'row [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<&'row [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_permission_id: Option<&'row str>,
}

impl<'row> From<&'row UserRow> for KeyInput<'row> {
    fn from(row: &'row UserRow) -> Self {
        Self {
            request_type: KeyOperation::Key,
            table_name: KeyOperation::Key,
            user_id: &row.user_id,
            team_id: row.team_id.as_deref(),
            agent_id: row.agent_id.as_deref(),
            duration: row.duration.as_deref(),
            key_alias: row.key_alias.as_deref(),
            models: row.models.as_deref(),
            aliases: row.aliases.as_ref(),
            config: row.config.as_ref(),
            permissions: row.permissions.as_ref(),
            blocked: row.blocked.as_ref(),
            spend: row.spend.as_ref(),
            budget_fallbacks: row.budget_fallbacks.as_ref(),
            budget_limits: row.budget_limits.as_deref(),
            metadata: row.metadata.as_ref(),
            max_parallel_requests: row.max_parallel_requests.as_ref(),
            tpm_limit: row.tpm_limit.as_ref(),
            rpm_limit: row.rpm_limit.as_ref(),
            allowed_cache_controls: row.allowed_cache_controls.as_deref(),
            model_max_budget: row.model_max_budget.as_ref(),
            model_rpm_limit: row.model_rpm_limit.as_ref(),
            model_tpm_limit: row.model_tpm_limit.as_ref(),
            mcp_rpm_limit: row.mcp_rpm_limit.as_ref(),
            tag_rpm_limit: row.tag_rpm_limit.as_ref(),
            guardrails: row.guardrails.as_deref(),
            policies: row.policies.as_deref(),
            prompts: row.prompts.as_deref(),
            object_permission_id: row.object_permission_id.as_deref(),
        }
    }
}
