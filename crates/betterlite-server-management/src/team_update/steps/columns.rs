use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::table_ops::columns::TeamColumn;
use rust_decimal::Decimal;
use serde_json::Number;

use super::super::error::TeamUpdateError;

// How a team column's JSON value becomes a stored token; the name table below pairs each column with one.
#[derive(Clone, Copy)]
enum ColumnKind {
    Text,
    Number,
    Integer,
    Boolean,
    TextArray,
    Json,
}

fn text_token(value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    if let JsonData::String(text) = value {
        return Ok(TokenValue::Text(text.clone()));
    }
    null_or_error(value, field, "string")
}

fn boolean_token(value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    if let JsonData::Bool(flag) = value {
        return Ok(TokenValue::Bool(*flag));
    }
    null_or_error(value, field, "boolean")
}

fn number_token(value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    let JsonData::Number(number) = value else {
        return null_or_error(value, field, "number");
    };
    decimal_token(number, field)
}

fn integer_token(value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    let JsonData::Number(number) = value else {
        return null_or_error(value, field, "whole number");
    };
    whole_token(number, field)
}

fn decimal_token(number: &Number, field: &str) -> Result<TokenValue, TeamUpdateError> {
    match number.to_string().parse::<Decimal>() {
        Ok(amount) => Ok(TokenValue::Number(amount)),
        Err(_error) => Err(TeamUpdateError::plain(&format!("{field} is not a number"))),
    }
}

fn whole_token(number: &Number, field: &str) -> Result<TokenValue, TeamUpdateError> {
    number
        .as_i64()
        .map(TokenValue::Integer)
        .ok_or_else(|| TeamUpdateError::plain(&format!("{field} is not a whole number")))
}

fn array_token(value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    let JsonData::Array(items) = value else {
        return null_or_error(value, field, "list");
    };
    let mut strings = Vec::with_capacity(items.len());
    for item in items {
        let JsonData::String(text) = item else {
            return Err(TeamUpdateError::plain(&format!(
                "{field} is not a list of strings"
            )));
        };
        strings.push(text.clone());
    }
    Ok(TokenValue::TextArray(strings))
}

fn null_or_error(value: &JsonData, field: &str, noun: &str) -> Result<TokenValue, TeamUpdateError> {
    if matches!(value, JsonData::Null) {
        return Ok(TokenValue::Null);
    }
    Err(TeamUpdateError::plain(&format!("{field} is not a {noun}")))
}

fn json_token(value: &JsonData) -> TokenValue {
    match value {
        JsonData::Null => TokenValue::Null,
        JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => TokenValue::Json(value.clone()),
    }
}

fn convert(kind: ColumnKind, value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    match kind {
        ColumnKind::Text => text_token(value, field),
        ColumnKind::Number => number_token(value, field),
        ColumnKind::Integer => integer_token(value, field),
        ColumnKind::Boolean => boolean_token(value, field),
        ColumnKind::TextArray => array_token(value, field),
        ColumnKind::Json => Ok(json_token(value)),
    }
}

fn column_of(name: &str) -> Option<(TeamColumn, ColumnKind)> {
    match name {
        "team_id" => Some((TeamColumn::TeamId, ColumnKind::Text)),
        "team_alias" => Some((TeamColumn::TeamAlias, ColumnKind::Text)),
        "organization_id" => Some((TeamColumn::OrganizationId, ColumnKind::Text)),
        "object_permission_id" => Some((TeamColumn::ObjectPermissionId, ColumnKind::Text)),
        "members_with_roles" => Some((TeamColumn::MembersWithRoles, ColumnKind::Json)),
        "metadata" => Some((TeamColumn::Metadata, ColumnKind::Json)),
        "max_budget" => Some((TeamColumn::MaxBudget, ColumnKind::Number)),
        "soft_budget" => Some((TeamColumn::SoftBudget, ColumnKind::Number)),
        "models" => Some((TeamColumn::Models, ColumnKind::TextArray)),
        "max_parallel_requests" => Some((TeamColumn::MaxParallelRequests, ColumnKind::Integer)),
        "tpm_limit" => Some((TeamColumn::TpmLimit, ColumnKind::Integer)),
        "rpm_limit" => Some((TeamColumn::RpmLimit, ColumnKind::Integer)),
        "tpd_limit" => Some((TeamColumn::TpdLimit, ColumnKind::Integer)),
        "budget_duration" => Some((TeamColumn::BudgetDuration, ColumnKind::Text)),
        "budget_reset_at" => Some((TeamColumn::BudgetResetAt, ColumnKind::Text)),
        "blocked" => Some((TeamColumn::Blocked, ColumnKind::Boolean)),
        "router_settings" => Some((TeamColumn::RouterSettings, ColumnKind::Json)),
        "team_member_permissions" => {
            Some((TeamColumn::TeamMemberPermissions, ColumnKind::TextArray))
        }
        "access_group_ids" => Some((TeamColumn::AccessGroupIds, ColumnKind::TextArray)),
        "policies" => Some((TeamColumn::Policies, ColumnKind::TextArray)),
        "default_team_member_models" => {
            Some((TeamColumn::DefaultTeamMemberModels, ColumnKind::TextArray))
        }
        "budget_limits" => Some((TeamColumn::BudgetLimits, ColumnKind::Json)),
        "model_id" => Some((TeamColumn::ModelId, ColumnKind::Integer)),
        "model_max_budget" => Some((TeamColumn::ModelMaxBudget, ColumnKind::Json)),
        "model_spend" => Some((TeamColumn::ModelSpend, ColumnKind::Json)),
        _ => None,
    }
}

// The team update's columns from the already jsonified key-value map; a leftover metadata-only key fails like Prisma's unknown argument.
pub fn team_write_values(
    updated_kv: &BTreeMap<String, JsonData>,
) -> Result<BTreeMap<TeamColumn, TokenValue>, TeamUpdateError> {
    let mut payload = BTreeMap::new();
    for (name, value) in updated_kv {
        let Some((column, kind)) = column_of(name) else {
            return Err(TeamUpdateError::plain(&format!(
                "Unknown argument `{name}` for the team update"
            )));
        };
        payload.insert(column, convert(kind, value, name)?);
    }
    Ok(payload)
}
