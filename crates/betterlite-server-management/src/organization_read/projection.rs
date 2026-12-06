use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::member_request_contracts::organization::OrganizationTableWithMembers;

pub const PASSWORD_FIELD: &str = "password";

// the raw LiteLLM_BudgetTable row Prisma dumps for the deprecated POST, relations included as nulls
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RawBudget {
    pub budget_id: String,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    pub max_budget: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    pub soft_budget: Option<Decimal>,
    #[serde(default)]
    pub max_parallel_requests: Option<i64>,
    #[serde(default)]
    pub tpm_limit: Option<i64>,
    #[serde(default)]
    pub rpm_limit: Option<i64>,
    #[serde(default)]
    pub tpd_limit: Option<i64>,
    #[serde(default)]
    pub model_max_budget: Option<Json>,
    #[serde(default)]
    pub budget_duration: Option<String>,
    #[serde(default)]
    pub budget_reset_at: Option<Timestamp>,
    #[serde(default)]
    pub allowed_models: Vec<String>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    pub temp_budget_increase: Option<Decimal>,
    #[serde(default)]
    pub temp_budget_expiry: Option<Timestamp>,
    pub created_at: Timestamp,
    pub created_by: String,
    pub updated_at: Timestamp,
    pub updated_by: String,
    #[serde(default)]
    pub organization: Option<Json>,
    #[serde(default)]
    pub projects: Option<Json>,
    #[serde(default)]
    pub keys: Option<Json>,
    #[serde(default)]
    pub end_users: Option<Json>,
    #[serde(default)]
    pub tags: Option<Json>,
    #[serde(default)]
    pub model_access_groups: Option<Json>,
    #[serde(default)]
    pub team_membership: Option<Json>,
    #[serde(default)]
    pub organization_membership: Option<Json>,
}

// the raw LiteLLM_OrganizationTable row Prisma dumps for the deprecated POST, relations included as nulls
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RawOrganization {
    pub organization_id: String,
    pub organization_alias: String,
    pub budget_id: String,
    pub metadata: Json,
    pub models: Vec<String>,
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    pub spend: Decimal,
    pub model_spend: Json,
    #[serde(default)]
    pub object_permission_id: Option<String>,
    pub created_at: Timestamp,
    pub created_by: String,
    pub updated_at: Timestamp,
    pub updated_by: String,
    #[serde(default)]
    pub litellm_budget_table: Option<RawBudget>,
    #[serde(default)]
    pub teams: Option<Json>,
    #[serde(default)]
    pub users: Option<Json>,
    #[serde(default)]
    pub keys: Option<Json>,
    #[serde(default)]
    pub members: Option<Json>,
    #[serde(default)]
    pub object_permission: Option<Json>,
}

// LiteLLM types the membership user as Any, so Prisma's dump would carry the stored password hash
pub fn redact_member_passwords(row: &mut OrganizationTableWithMembers) {
    for member in &mut row.members {
        let Some(JsonData::Object(user)) = member.user.as_mut() else {
            continue;
        };
        if user.contains_key(PASSWORD_FIELD) {
            user.insert(PASSWORD_FIELD.to_owned(), JsonData::Null);
        }
    }
}
