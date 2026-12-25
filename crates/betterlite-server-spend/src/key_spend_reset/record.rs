use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

// The columns find_unique reads off LiteLLM_VerificationToken, plus its included litellm_budget_table relation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct KeyRecord {
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub spend: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub max_budget: Option<Decimal>,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub budget_limits: Option<JsonData>,
    #[serde(default)]
    pub litellm_budget_table: Option<BudgetRelation>,
}

// The include's row: the validation reads only the budget's ceiling.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct BudgetRelation {
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub max_budget: Option<Decimal>,
}

// What the spend update returns: update_key_fn reads the refreshed key's two budget fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct UpdatedKey {
    #[serde(default, with = "rust_decimal::serde::float_option")]
    pub max_budget: Option<Decimal>,
    #[serde(default)]
    pub budget_reset_at: Option<String>,
}

// reset_key_spend_fn's dict, in its field order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResetSpendResponse {
    pub key_hash: String,
    #[serde(serialize_with = "rust_decimal::serde::float::serialize")]
    pub spend: Decimal,
    #[serde(serialize_with = "rust_decimal::serde::float::serialize")]
    pub previous_spend: Decimal,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    pub max_budget: Option<Decimal>,
    pub budget_reset_at: Option<String>,
}
