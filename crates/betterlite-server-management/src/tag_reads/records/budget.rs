use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::key_policy_fields::{microsecond_precision, zulu_datetime};

// The LiteLLM_BudgetTable row FastAPI serializes under a tag, in pydantic's JSON mode with Z dates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BudgetTableRecord {
    pub budget_id: Option<String>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub max_budget: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub soft_budget: Option<Decimal>,
    pub max_parallel_requests: Option<i64>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub tpd_limit: Option<i64>,
    pub model_max_budget: Option<JsonData>,
    pub budget_duration: Option<String>,
    pub budget_reset_at: Option<String>,
    pub allowed_models: Option<Vec<String>>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub temp_budget_increase: Option<Decimal>,
    pub temp_budget_expiry: Option<String>,
    pub created_at: String,
    pub created_by: String,
    pub updated_at: String,
    pub updated_by: String,
    // Prisma declares these eight relation edges on LiteLLM_BudgetTable; an unloaded one serializes as null.
    pub organization: Option<JsonData>,
    pub projects: Option<JsonData>,
    pub keys: Option<JsonData>,
    pub end_users: Option<JsonData>,
    pub tags: Option<JsonData>,
    pub model_access_groups: Option<JsonData>,
    pub team_membership: Option<JsonData>,
    pub organization_membership: Option<JsonData>,
}

// The budget columns to_jsonb hands back from the linked row; the relation edges stay unloaded.
#[derive(Debug, Clone, Deserialize)]
pub struct StoredBudgetRow {
    #[serde(default)]
    budget_id: Option<String>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    max_budget: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    soft_budget: Option<Decimal>,
    #[serde(default)]
    max_parallel_requests: Option<i64>,
    #[serde(default)]
    tpm_limit: Option<i64>,
    #[serde(default)]
    rpm_limit: Option<i64>,
    #[serde(default)]
    tpd_limit: Option<i64>,
    #[serde(default)]
    model_max_budget: Option<JsonData>,
    #[serde(default)]
    budget_duration: Option<String>,
    #[serde(default)]
    budget_reset_at: Option<Timestamp>,
    #[serde(default)]
    allowed_models: Option<Vec<String>>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    temp_budget_increase: Option<Decimal>,
    #[serde(default)]
    temp_budget_expiry: Option<Timestamp>,
    created_at: Timestamp,
    created_by: String,
    updated_at: Timestamp,
    updated_by: String,
}

impl StoredBudgetRow {
    #[must_use]
    pub fn into_record(self) -> BudgetTableRecord {
        BudgetTableRecord {
            budget_id: self.budget_id,
            max_budget: self.max_budget,
            soft_budget: self.soft_budget,
            max_parallel_requests: self.max_parallel_requests,
            tpm_limit: self.tpm_limit,
            rpm_limit: self.rpm_limit,
            tpd_limit: self.tpd_limit,
            model_max_budget: self.model_max_budget,
            budget_duration: self.budget_duration,
            budget_reset_at: self
                .budget_reset_at
                .map(|timestamp| zulu_datetime(microsecond_precision(timestamp.utc()))),
            allowed_models: self.allowed_models,
            temp_budget_increase: self.temp_budget_increase,
            temp_budget_expiry: self
                .temp_budget_expiry
                .map(|timestamp| zulu_datetime(microsecond_precision(timestamp.utc()))),
            created_at: zulu_datetime(microsecond_precision(self.created_at.utc())),
            created_by: self.created_by,
            updated_at: zulu_datetime(microsecond_precision(self.updated_at.utc())),
            updated_by: self.updated_by,
            organization: None,
            projects: None,
            keys: None,
            end_users: None,
            tags: None,
            model_access_groups: None,
            team_membership: None,
            organization_membership: None,
        }
    }
}
