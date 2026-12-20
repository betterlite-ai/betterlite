use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{
    JsonData, LiteLLMBudgetTableFull, LiteLLMObjectPermissionTable, Timestamp,
};
use betterlite_db::identity_rows::PydanticBool;
use betterlite_db::identity_rows::end_user::{LiteLLMEndUserTable, Region};
use betterlite_db::table_ops::rows::RowDecoder as _;
use betterlite_server_base::audit_events::record::timestamp_text;
use rust_decimal::Decimal;
use serde::de::Error as _;
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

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
    #[serde(
        default,
        deserialize_with = "deserialize_budget_table",
        serialize_with = "serialize_budget_table"
    )]
    pub litellm_budget_table: Option<LiteLLMBudgetTableFull>,
    #[serde(default)]
    pub object_permission_id: Option<String>,
    #[serde(default)]
    pub object_permission: Option<LiteLLMObjectPermissionTable>,
}

// serde flatten buffers a null as a unit, which rust_decimal's optional visitor rejects, so the include row decodes through the row decoder.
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
    LiteLLMBudgetTableFull::decode_row(&text)
        .map(Some)
        .map_err(D::Error::custom)
}

// pydantic writes the Prisma row's UTC datetimes with a trailing Z; pub keeps clippy's ref_option off the &Option field.
pub fn serialize_budget_table<S>(
    table: &Option<LiteLLMBudgetTableFull>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let Some(present) = table else {
        return serializer.serialize_none();
    };
    let encoded = serde_json::to_value(present).map_err(S::Error::custom)?;
    let JsonData::Object(mut fields) =
        serde_json::from_value::<JsonData>(encoded).map_err(S::Error::custom)?
    else {
        return Err(S::Error::custom("the budget include is not a JSON object"));
    };
    fields.insert(
        "budget_reset_at".to_owned(),
        optional_timestamp(present.budget_reset_at),
    );
    fields.insert(
        "temp_budget_expiry".to_owned(),
        optional_timestamp(present.budget.temp_budget_expiry),
    );
    fields.insert(
        "created_at".to_owned(),
        JsonData::String(pydantic_timestamp(present.created_at)),
    );
    JsonData::Object(fields).serialize(serializer)
}

fn optional_timestamp(timestamp: Option<Timestamp>) -> JsonData {
    timestamp.map_or(JsonData::Null, |value| {
        JsonData::String(pydantic_timestamp(value))
    })
}

fn pydantic_timestamp(timestamp: Timestamp) -> String {
    match timestamp {
        Timestamp::Aware(time) => timestamp_text(time, "Z"),
        Timestamp::Naive(time) => timestamp_text(time.and_utc().fixed_offset(), "Z"),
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

// The block response is the raw table row; the include relations stay null like Prisma's no-include read.
pub fn blocked_row(value: JsonData) -> Result<LiteLLMEndUserTable, StoreError> {
    serde_json::from_value(serde_json::to_value(value).map_err(StoreError::Row)?)
        .map_err(StoreError::Row)
}
