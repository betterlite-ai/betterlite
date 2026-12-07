use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_server_management::key_policy_fields::{microsecond_precision, zulu_datetime};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Deserialize;
use serde_json::Number;

use crate::member_budget_patch::patch::BUDGET_RESET_AT;

// The LiteLLM_BudgetTable columns the member helpers read back, keeping each column's stored type.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BudgetRecord {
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
    pub model_max_budget: Option<JsonData>,
    #[serde(default)]
    pub budget_duration: Option<String>,
    #[serde(default)]
    pub budget_reset_at: Option<Timestamp>,
    #[serde(default)]
    pub allowed_models: Option<Vec<String>>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    pub temp_budget_increase: Option<Decimal>,
    #[serde(default)]
    pub temp_budget_expiry: Option<Timestamp>,
}

fn decimal_value(amount: Decimal) -> JsonData {
    amount
        .to_f64()
        .and_then(Number::from_f64)
        .map_or(JsonData::Null, JsonData::Number)
}

impl BudgetRecord {
    // model_dump(): every column the budget helpers read, an absent one written as null.
    #[must_use]
    pub fn values(&self) -> BTreeMap<String, JsonData> {
        let mut values = self.limit_values();
        values.extend(self.member_values());
        values
    }

    fn limit_values(&self) -> BTreeMap<String, JsonData> {
        let mut values = BTreeMap::new();
        values.insert(
            "budget_id".to_owned(),
            JsonData::String(self.budget_id.clone()),
        );
        values.insert(
            "max_budget".to_owned(),
            self.max_budget.map_or(JsonData::Null, decimal_value),
        );
        values.insert(
            "soft_budget".to_owned(),
            self.soft_budget.map_or(JsonData::Null, decimal_value),
        );
        values.insert(
            "max_parallel_requests".to_owned(),
            self.max_parallel_requests.map_or(JsonData::Null, |limit| {
                JsonData::Number(Number::from(limit))
            }),
        );
        values.insert(
            "tpm_limit".to_owned(),
            self.tpm_limit.map_or(JsonData::Null, |limit| {
                JsonData::Number(Number::from(limit))
            }),
        );
        values.insert(
            "rpm_limit".to_owned(),
            self.rpm_limit.map_or(JsonData::Null, |limit| {
                JsonData::Number(Number::from(limit))
            }),
        );
        values.insert(
            "tpd_limit".to_owned(),
            self.tpd_limit.map_or(JsonData::Null, |limit| {
                JsonData::Number(Number::from(limit))
            }),
        );
        values
    }

    fn member_values(&self) -> BTreeMap<String, JsonData> {
        [
            (
                "model_max_budget",
                self.model_max_budget.clone().unwrap_or(JsonData::Null),
            ),
            (
                "budget_duration",
                self.budget_duration
                    .clone()
                    .map_or(JsonData::Null, JsonData::String),
            ),
            (
                BUDGET_RESET_AT,
                self.budget_reset_at.map_or(JsonData::Null, |timestamp| {
                    JsonData::String(zulu_datetime(microsecond_precision(timestamp.utc())))
                }),
            ),
            (
                "allowed_models",
                self.allowed_models
                    .as_ref()
                    .map_or(JsonData::Null, |models| {
                        JsonData::Array(models.iter().cloned().map(JsonData::String).collect())
                    }),
            ),
            (
                "temp_budget_increase",
                self.temp_budget_increase
                    .map_or(JsonData::Null, decimal_value),
            ),
            (
                "temp_budget_expiry",
                self.temp_budget_expiry.map_or(JsonData::Null, |timestamp| {
                    JsonData::String(zulu_datetime(microsecond_precision(timestamp.utc())))
                }),
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
    }

    // An inherited window is carried only when the column holds a time; a null column carries nothing.
    #[must_use]
    pub fn reset_value(&self) -> Option<JsonData> {
        self.budget_reset_at.map(|timestamp| {
            JsonData::String(zulu_datetime(microsecond_precision(timestamp.utc())))
        })
    }
}
