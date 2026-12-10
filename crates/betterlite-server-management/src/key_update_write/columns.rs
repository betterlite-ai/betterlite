use super::error::UpdateError;
use crate::key_patch_fields::Row;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::columns::{TokenColumn, TokenSqlType};
use betterlite_db::key_repository::table::{TokenValue, TokenWrite};
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use serde::de::DeserializeOwned;

// Compared with betterlite-server/src/key_persistence/writes.rs::key_write:
// creation binds its Row verbatim and returns WriteError; this update boundary must
// first jsonify top-level objects and preserve field-specific serde errors, Decimal,
// and the shared Timestamp decoder (aware or naive, unlike creation's RFC3339 parser).
// Importing the server here would create a dependency cycle. Its writes.rs is outside
// B1220's scope, so retain this adapter until that owner can share the column binder
// through betterlite-db; the two callers must keep their distinct preprocessing.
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
