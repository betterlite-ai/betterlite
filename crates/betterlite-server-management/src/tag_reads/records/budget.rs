use betterlite_db::budget_permission_rows::JsonData;
use chrono::{DateTime, NaiveDateTime};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::key_policy_fields::{microsecond_precision, zulu_datetime};
use crate::tag_reads::error::TagReadError;

// The LiteLLM_BudgetTable row FastAPI serializes under a tag, with Z dates and float amounts and no relation edge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetTableRecord {
    #[serde(default)]
    pub budget_id: Option<String>,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub max_budget: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::float_option")]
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
    pub model_max_budget: Option<JsonData>,
    #[serde(default)]
    pub budget_duration: Option<String>,
    #[serde(default)]
    pub budget_reset_at: Option<String>,
    #[serde(default)]
    pub allowed_models: Option<Vec<String>>,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub temp_budget_increase: Option<Decimal>,
    #[serde(default)]
    pub temp_budget_expiry: Option<String>,
    pub created_at: String,
    pub created_by: String,
    pub updated_at: String,
    pub updated_by: String,
    #[serde(default)]
    pub organization: Option<JsonData>,
    #[serde(default)]
    pub projects: Option<JsonData>,
    #[serde(default)]
    pub keys: Option<JsonData>,
    #[serde(default)]
    pub end_users: Option<JsonData>,
    #[serde(default)]
    pub tags: Option<JsonData>,
    #[serde(default)]
    pub model_access_groups: Option<JsonData>,
    #[serde(default)]
    pub team_membership: Option<JsonData>,
    #[serde(default)]
    pub organization_membership: Option<JsonData>,
}

impl BudgetTableRecord {
    // to_jsonb hands a stored time over as plain text; Prisma's datetime is UTC, and pydantic writes it with Z.
    pub fn with_zulu_dates(mut self) -> Result<Self, TagReadError> {
        self.budget_reset_at = self.budget_reset_at.as_deref().map(zulu_text).transpose()?;
        self.temp_budget_expiry = self
            .temp_budget_expiry
            .as_deref()
            .map(zulu_text)
            .transpose()?;
        self.created_at = zulu_text(self.created_at.as_str())?;
        self.updated_at = zulu_text(self.updated_at.as_str())?;
        Ok(self)
    }
}

fn zulu_text(text: &str) -> Result<String, TagReadError> {
    let naive = match text.parse::<NaiveDateTime>() {
        Ok(value) => value,
        Err(_) => DateTime::parse_from_rfc3339(text)
            .map(|value| value.naive_utc())
            .map_err(|cause| TagReadError::Internal {
                message: format!("the stored time {text} is not readable: {cause}"),
            })?,
    };
    Ok(zulu_datetime(microsecond_precision(naive.and_utc())))
}
