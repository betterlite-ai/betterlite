use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Deserialize;
use serde_json::Number;

use crate::member_budget_patch::patch::{
    BUDGET_RESET_AT, integer_value, list_value, timestamp_value,
};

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

fn optional_decimal(amount: Option<Decimal>) -> JsonData {
    amount.map_or(JsonData::Null, decimal_value)
}

fn optional_list(models: Option<Vec<String>>) -> JsonData {
    models.as_deref().map_or(JsonData::Null, list_value)
}

fn optional_limit(limit: Option<i64>) -> JsonData {
    limit.map_or(JsonData::Null, integer_value)
}

fn optional_string(text: Option<String>) -> JsonData {
    text.map_or(JsonData::Null, JsonData::String)
}

fn optional_timestamp(timestamp: Option<Timestamp>) -> JsonData {
    timestamp.map_or(JsonData::Null, timestamp_value)
}

impl BudgetRecord {
    // model_dump(): every column the budget helpers read, an absent one written as null.
    #[must_use]
    pub fn values(&self) -> BTreeMap<String, JsonData> {
        let mut values = self.usage_columns();
        values.extend(self.allowance_columns());
        values
    }

    // The identity column and the caps that make a row meaningful.
    fn usage_columns(&self) -> BTreeMap<String, JsonData> {
        [
            ("budget_id", JsonData::String(self.budget_id.clone())),
            ("max_budget", optional_decimal(self.max_budget)),
            ("soft_budget", optional_decimal(self.soft_budget)),
            (
                "max_parallel_requests",
                optional_limit(self.max_parallel_requests),
            ),
            ("tpm_limit", optional_limit(self.tpm_limit)),
            ("rpm_limit", optional_limit(self.rpm_limit)),
            ("tpd_limit", optional_limit(self.tpd_limit)),
            (
                "model_max_budget",
                self.model_max_budget.clone().unwrap_or(JsonData::Null),
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
    }

    // The spend window and the allowances a member row also carries.
    fn allowance_columns(&self) -> BTreeMap<String, JsonData> {
        [
            (
                "budget_duration",
                optional_string(self.budget_duration.clone()),
            ),
            (BUDGET_RESET_AT, optional_timestamp(self.budget_reset_at)),
            ("allowed_models", optional_list(self.allowed_models.clone())),
            (
                "temp_budget_increase",
                optional_decimal(self.temp_budget_increase),
            ),
            (
                "temp_budget_expiry",
                optional_timestamp(self.temp_budget_expiry),
            ),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
    }

    // An inherited window is carried only when the column holds a time; a null column carries nothing.
    #[must_use]
    pub fn reset_value(&self) -> Option<JsonData> {
        self.budget_reset_at.map(timestamp_value)
    }
}
