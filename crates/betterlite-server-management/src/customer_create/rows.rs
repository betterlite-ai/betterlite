use betterlite_db::budget_permission_rows::{
    JsonData, LiteLLMBudgetTableFull, LiteLLMObjectPermissionTable,
};
use betterlite_db::identity_rows::PydanticBool;
use betterlite_db::identity_rows::end_user::{LiteLLMEndUserTable, Region};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::error::StoreError;

// types/proxy/management_endpoints/customer_endpoints.py CustomerResponse: the end-user row with the full budget
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomerResponse {
    pub user_id: String,
    pub blocked: PydanticBool,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(
        default,
        serialize_with = "rust_decimal::serde::float::serialize",
        deserialize_with = "decimal_or_zero"
    )]
    pub spend: Decimal,
    #[serde(default)]
    pub allowed_model_region: Option<Region>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub budget_id: Option<String>,
    #[serde(default)]
    pub litellm_budget_table: Option<LiteLLMBudgetTableFull>,
    #[serde(default)]
    pub object_permission_id: Option<String>,
    #[serde(default)]
    pub object_permission: Option<LiteLLMObjectPermissionTable>,
}

impl CustomerResponse {
    // The include row END_USER_ONE_SQL returns carries the budget's server-managed columns too.
    pub fn from_include(text: &str) -> Result<Self, StoreError> {
        serde_json::from_str(text).map_err(StoreError::Row)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockUsersResponse {
    pub blocked_users: Vec<LiteLLMEndUserTable>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnblockUsersResponse {
    pub blocked_users: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeleteCustomersResponse {
    pub deleted_customers: i64,
    pub message: String,
}

// B720's own row model hides this decoder, and a null spend reads as pydantic's 0.0 default.
fn decimal_or_zero<'de, D>(deserializer: D) -> Result<Decimal, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct ArbitraryDecimal(#[serde(with = "rust_decimal::serde::arbitrary_precision")] Decimal);
    let value = Option::<ArbitraryDecimal>::deserialize(deserializer)?;
    Ok(value.map_or(Decimal::ZERO, |wrapper| wrapper.0))
}

// The block response is the raw table row; the include relations stay null like Prisma's no-include read.
pub fn blocked_row(value: JsonData) -> Result<LiteLLMEndUserTable, StoreError> {
    serde_json::from_value(serde_json::to_value(value).map_err(StoreError::Row)?)
        .map_err(StoreError::Row)
}
