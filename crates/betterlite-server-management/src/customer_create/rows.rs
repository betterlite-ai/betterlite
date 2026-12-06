use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{
    JsonData, LiteLLMBudgetTable, LiteLLMBudgetTableFull, LiteLLMObjectPermissionTable, Timestamp,
};
use betterlite_db::identity_rows::PydanticBool;
use betterlite_db::identity_rows::end_user::{LiteLLMEndUserTable, Region};
use rust_decimal::Decimal;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

use super::error::StoreError;

// types/proxy/management_endpoints/customer_endpoints.py CustomerResponse: the end-user row with the full budget
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomerResponse {
    pub user_id: String,
    pub blocked: PydanticBool,
    #[serde(default)]
    pub alias: Option<String>,
    // The Prisma client rejects a null in this non-nullable column before the response model sees it.
    #[serde(default, with = "rust_decimal::serde::float")]
    pub spend: Decimal,
    #[serde(default)]
    pub allowed_model_region: Option<Region>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub budget_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_budget_table")]
    pub litellm_budget_table: Option<LiteLLMBudgetTableFull>,
    #[serde(default)]
    pub object_permission_id: Option<String>,
    #[serde(default)]
    pub object_permission: Option<LiteLLMObjectPermissionTable>,
}

#[derive(Deserialize)]
struct BudgetServerFields {
    #[serde(default)]
    budget_reset_at: Option<Timestamp>,
    created_at: Timestamp,
}

// serde flatten buffers a null as a unit, which rust_decimal's optional visitor rejects, so the include row decodes outside the flattened wrapper.
pub(crate) fn deserialize_budget_table<'de, D>(
    deserializer: D,
) -> Result<Option<LiteLLMBudgetTableFull>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(fields) = Option::<BTreeMap<String, JsonData>>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let text = serde_json::to_string(&fields).map_err(D::Error::custom)?;
    let budget: LiteLLMBudgetTable = serde_json::from_str(&text).map_err(D::Error::custom)?;
    let server: BudgetServerFields = serde_json::from_str(&text).map_err(D::Error::custom)?;
    Ok(Some(LiteLLMBudgetTableFull {
        budget,
        budget_reset_at: server.budget_reset_at,
        created_at: server.created_at,
    }))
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

// The block response is the raw table row; the include relations stay null like Prisma's no-include read.
pub fn blocked_row(value: JsonData) -> Result<LiteLLMEndUserTable, StoreError> {
    serde_json::from_value(serde_json::to_value(value).map_err(StoreError::Row)?)
        .map_err(StoreError::Row)
}
