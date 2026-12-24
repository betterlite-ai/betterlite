use std::collections::BTreeMap;
use std::str::FromStr as _;

use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::key_repository::table::columns::{TokenColumn, TokenSqlType};
use betterlite_db::key_repository::table::{TokenValue, TokenWrite};
use betterlite_db::key_user_writes::columns::{UserColumn, UserWrite};
use chrono::DateTime;
use rust_decimal::Decimal;

use super::Row;

// Every column of the key table, so a payload name maps to its typed column and its SQL type.
const KEY_COLUMNS: &[TokenColumn] = &[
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

const USER_COLUMNS: &[UserColumn] = &[
    UserColumn::UserId,
    UserColumn::UserAlias,
    UserColumn::TeamId,
    UserColumn::SsoUserId,
    UserColumn::OrganizationId,
    UserColumn::ObjectPermissionId,
    UserColumn::Password,
    UserColumn::PasswordResetRequired,
    UserColumn::LastBreachCheckAt,
    UserColumn::Teams,
    UserColumn::UserRole,
    UserColumn::MaxBudget,
    UserColumn::Spend,
    UserColumn::UserEmail,
    UserColumn::Models,
    UserColumn::Metadata,
    UserColumn::MaxParallelRequests,
    UserColumn::TpmLimit,
    UserColumn::RpmLimit,
    UserColumn::BudgetDuration,
    UserColumn::BudgetResetAt,
    UserColumn::AllowedCacheControls,
    UserColumn::Policies,
    UserColumn::ModelSpend,
    UserColumn::ModelMaxBudget,
    UserColumn::CreatedAt,
    UserColumn::UpdatedAt,
];

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("the key payload field {field} is not a column")]
    UnknownKey { field: String },
    #[error("the user payload field {field} is not a column")]
    UnknownUser { field: String },
    #[error("the {field} value does not fit its column")]
    Column { field: &'static str },
}

// A Prisma call hands every key of the dict to the table, so a name outside the table is a failed write.
pub fn key_write(row: &Row) -> Result<TokenWrite, WriteError> {
    for name in row.keys() {
        if key_column(name).is_none() {
            return Err(WriteError::UnknownKey {
                field: name.clone(),
            });
        }
    }
    let mut fields = BTreeMap::new();
    for column in KEY_COLUMNS {
        let Some(value) = row.get(column.name()) else {
            continue;
        };
        fields.insert(
            *column,
            write_value(column.name(), column.sql_type(), value)?,
        );
    }
    Ok(TokenWrite(fields))
}

pub fn user_write(row: &Row) -> Result<UserWrite, WriteError> {
    let mut fields = BTreeMap::new();
    for (name, raw) in row {
        let Some(column) = user_column(name) else {
            return Err(WriteError::UnknownUser {
                field: name.clone(),
            });
        };
        let definition = column.definition();
        let value = write_value(definition.name, definition.sql_type, raw)?;
        fields.insert(column, value);
    }
    Ok(UserWrite(fields))
}

fn key_column(name: &str) -> Option<TokenColumn> {
    KEY_COLUMNS
        .iter()
        .copied()
        .find(|column| column.name() == name)
}

fn user_column(name: &str) -> Option<UserColumn> {
    USER_COLUMNS
        .iter()
        .copied()
        .find(|column| column.definition().name == name)
}

fn write_value(
    field: &'static str,
    sql_type: TokenSqlType,
    value: &JsonData,
) -> Result<TokenValue, WriteError> {
    match (sql_type, value) {
        (_, JsonData::Null) => Ok(TokenValue::Null),
        (TokenSqlType::Text, JsonData::String(text)) => Ok(TokenValue::Text(text.clone())),
        (TokenSqlType::Boolean, JsonData::Bool(flag)) => Ok(TokenValue::Bool(*flag)),
        (TokenSqlType::BigInt, JsonData::Number(number)) => number
            .as_i64()
            .map(TokenValue::Integer)
            .ok_or(WriteError::Column { field }),
        (TokenSqlType::DoublePrecision, JsonData::Number(number)) => {
            Decimal::from_str(&number.to_string())
                .map(TokenValue::Number)
                .map_err(|_error| WriteError::Column { field })
        }
        (TokenSqlType::Json, payload) => Ok(TokenValue::Json(payload.clone())),
        (TokenSqlType::Timestamp, JsonData::String(text)) => DateTime::parse_from_rfc3339(text)
            .map(Timestamp::Aware)
            .map(TokenValue::Timestamp)
            .map_err(|_error| WriteError::Column { field }),
        (TokenSqlType::TextArray, JsonData::Array(items)) => {
            let mut texts = Vec::with_capacity(items.len());
            for item in items {
                let JsonData::String(text) = item else {
                    return Err(WriteError::Column { field });
                };
                texts.push(text.clone());
            }
            Ok(TokenValue::TextArray(texts))
        }
        (
            TokenSqlType::Text
            | TokenSqlType::Boolean
            | TokenSqlType::BigInt
            | TokenSqlType::DoublePrecision
            | TokenSqlType::Timestamp
            | TokenSqlType::TextArray,
            _,
        ) => Err(WriteError::Column { field }),
    }
}
