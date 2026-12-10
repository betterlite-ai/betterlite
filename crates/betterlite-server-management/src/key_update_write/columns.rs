use super::error::UpdateError;
use crate::key_patch_fields::Row;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::columns::{TokenColumn, TokenSqlType};
use betterlite_db::key_repository::table::{TokenValue, TokenWrite};
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use serde::de::DeserializeOwned;

// Unlike out-of-scope server key_persistence::writes::key_write, updates jsonify objects and preserve serde field errors and Timestamp decoding; direct reuse cycles crates (comparison in report).
const COLUMNS: &[TokenColumn] = &[
    TokenColumn::Token,
    TokenColumn::KeyName,
    TokenColumn::KeyAlias,
    TokenColumn::SoftBudgetCooldown,
    TokenColumn::Spend,
    TokenColumn::TotalSpend,
    TokenColumn::Expires,
    TokenColumn::Models,
    TokenColumn::Aliases,
    TokenColumn::Config,
    TokenColumn::RouterSettings,
    TokenColumn::UserId,
    TokenColumn::TeamId,
    TokenColumn::AgentId,
    TokenColumn::ProjectId,
    TokenColumn::Permissions,
    TokenColumn::MaxParallelRequests,
    TokenColumn::Metadata,
    TokenColumn::Blocked,
    TokenColumn::TpmLimit,
    TokenColumn::RpmLimit,
    TokenColumn::TpdLimit,
    TokenColumn::MaxBudget,
    TokenColumn::BudgetDuration,
    TokenColumn::BudgetResetAt,
    TokenColumn::AllowedCacheControls,
    TokenColumn::AllowedRoutes,
    TokenColumn::KeyType,
    TokenColumn::Policies,
    TokenColumn::AccessGroupIds,
    TokenColumn::ModelSpend,
    TokenColumn::ModelMaxBudget,
    TokenColumn::BudgetFallbacks,
    TokenColumn::BudgetId,
    TokenColumn::OrganizationId,
    TokenColumn::ObjectPermissionId,
    TokenColumn::CreatedAt,
    TokenColumn::CreatedBy,
    TokenColumn::UpdatedAt,
    TokenColumn::UpdatedBy,
    TokenColumn::SettingsUpdatedAt,
    TokenColumn::LastActive,
    TokenColumn::RotationCount,
    TokenColumn::AutoRotate,
    TokenColumn::RotationInterval,
    TokenColumn::LastRotationAt,
    TokenColumn::KeyRotationAt,
    TokenColumn::BudgetLimits,
];

// The prepared patch has already passed B894; B124 stringifies top-level objects before binding.
pub(super) fn token_write(patch: &Row) -> Result<TokenWrite, UpdateError> {
    let mut fields = TokenWrite::default();
    for (name, value) in jsonify_object(patch, &SerdeJsonEncoder) {
        let column = COLUMNS
            .iter()
            .copied()
            .find(|column| column.name() == name)
            .ok_or_else(|| UpdateError::UnknownColumn(name.clone()))?;
        let bound = if matches!(value, JsonData::Null) {
            TokenValue::Null
        } else {
            match column.sql_type() {
                TokenSqlType::Text => TokenValue::Text(convert(&name, &value)?),
                TokenSqlType::Boolean => TokenValue::Bool(convert(&name, &value)?),
                TokenSqlType::BigInt => TokenValue::Integer(convert(&name, &value)?),
                TokenSqlType::DoublePrecision => TokenValue::Number(convert(&name, &value)?),
                TokenSqlType::Json => TokenValue::Json(value),
                TokenSqlType::Timestamp => TokenValue::Timestamp(convert(&name, &value)?),
                TokenSqlType::TextArray => TokenValue::TextArray(convert(&name, &value)?),
            }
        };
        fields.0.insert(column, bound);
    }
    Ok(fields)
}

fn convert<T>(field: &str, value: &JsonData) -> Result<T, UpdateError>
where
    T: DeserializeOwned,
{
    let serialized = serde_json::to_string(value).map_err(|source| UpdateError::Field {
        field: field.to_owned(),
        source,
    })?;
    serde_json::from_str(&serialized).map_err(|source| UpdateError::Field {
        field: field.to_owned(),
        source,
    })
}
