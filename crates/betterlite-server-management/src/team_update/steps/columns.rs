use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::table_ops::columns::TeamColumn;
use rust_decimal::Decimal;

use super::super::error::TeamUpdateError;

fn text(value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    match value {
        JsonData::String(text) => Ok(TokenValue::Text(text.clone())),
        JsonData::Null => Ok(TokenValue::Null),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_) => {
            Err(TeamUpdateError::plain(format!("{field} is not a string")))
        }
    }
}

fn number(value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    match value {
        JsonData::Number(number) => number
            .to_string()
            .parse::<Decimal>()
            .map(TokenValue::Number)
            .map_err(|_error| TeamUpdateError::plain(format!("{field} is not a number"))),
        JsonData::Null => Ok(TokenValue::Null),
        JsonData::Bool(_) | JsonData::String(_) | JsonData::Array(_) | JsonData::Object(_) => {
            Err(TeamUpdateError::plain(format!("{field} is not a number")))
        }
    }
}

fn integer(value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    match value {
        JsonData::Number(number) => number
            .as_i64()
            .map(TokenValue::Integer)
            .ok_or_else(|| TeamUpdateError::plain(format!("{field} is not a whole number"))),
        JsonData::Null => Ok(TokenValue::Null),
        JsonData::Bool(_) | JsonData::String(_) | JsonData::Array(_) | JsonData::Object(_) => Err(
            TeamUpdateError::plain(format!("{field} is not a whole number")),
        ),
    }
}

fn array(value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    match value {
        JsonData::Array(items) => {
            let mut strings = Vec::with_capacity(items.len());
            for item in items {
                let JsonData::String(text) = item else {
                    return Err(TeamUpdateError::plain(format!(
                        "{field} is not a list of strings"
                    )));
                };
                strings.push(text.clone());
            }
            Ok(TokenValue::TextArray(strings))
        }
        JsonData::Null => Ok(TokenValue::Null),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Object(_) => {
            Err(TeamUpdateError::plain(format!("{field} is not a list")))
        }
    }
}

fn json(value: &JsonData) -> TokenValue {
    match value {
        JsonData::Null => TokenValue::Null,
        JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => TokenValue::Json(value.clone()),
    }
}

fn token_for(
    column: TeamColumn,
    value: &JsonData,
    field: &str,
) -> Result<TokenValue, TeamUpdateError> {
    match column {
        TeamColumn::TeamId
        | TeamColumn::TeamAlias
        | TeamColumn::OrganizationId
        | TeamColumn::ObjectPermissionId
        | TeamColumn::BudgetDuration
        | TeamColumn::BudgetResetAt => text(value, field),
        TeamColumn::MaxBudget | TeamColumn::SoftBudget | TeamColumn::Spend => number(value, field),
        TeamColumn::TpmLimit
        | TeamColumn::RpmLimit
        | TeamColumn::TpdLimit
        | TeamColumn::MaxParallelRequests
        | TeamColumn::ModelId => integer(value, field),
        TeamColumn::Blocked => blocked(value, field),
        TeamColumn::Models
        | TeamColumn::AccessGroupIds
        | TeamColumn::DefaultTeamMemberModels
        | TeamColumn::TeamMemberPermissions
        | TeamColumn::Policies
        | TeamColumn::Admins
        | TeamColumn::Members => array(value, field),
        TeamColumn::MembersWithRoles
        | TeamColumn::Metadata
        | TeamColumn::ModelSpend
        | TeamColumn::ModelMaxBudget
        | TeamColumn::RouterSettings
        | TeamColumn::BudgetLimits
        | TeamColumn::AllowTeamGuardrailConfig => Ok(json(value)),
        TeamColumn::CreatedAt | TeamColumn::UpdatedAt => Err(TeamUpdateError::plain(format!(
            "{field} is not a team write field"
        ))),
    }
}

fn blocked(value: &JsonData, field: &str) -> Result<TokenValue, TeamUpdateError> {
    match value {
        JsonData::Bool(flag) => Ok(TokenValue::Bool(*flag)),
        JsonData::Null => Ok(TokenValue::Null),
        JsonData::Number(_) | JsonData::String(_) | JsonData::Array(_) | JsonData::Object(_) => {
            Err(TeamUpdateError::plain(format!("{field} is not a boolean")))
        }
    }
}

fn column_of(name: &str) -> Option<TeamColumn> {
    match name {
        "team_id" => Some(TeamColumn::TeamId),
        "team_alias" => Some(TeamColumn::TeamAlias),
        "organization_id" => Some(TeamColumn::OrganizationId),
        "object_permission_id" => Some(TeamColumn::ObjectPermissionId),
        "members_with_roles" => Some(TeamColumn::MembersWithRoles),
        "metadata" => Some(TeamColumn::Metadata),
        "max_budget" => Some(TeamColumn::MaxBudget),
        "soft_budget" => Some(TeamColumn::SoftBudget),
        "models" => Some(TeamColumn::Models),
        "max_parallel_requests" => Some(TeamColumn::MaxParallelRequests),
        "tpm_limit" => Some(TeamColumn::TpmLimit),
        "rpm_limit" => Some(TeamColumn::RpmLimit),
        "tpd_limit" => Some(TeamColumn::TpdLimit),
        "budget_duration" => Some(TeamColumn::BudgetDuration),
        "budget_reset_at" => Some(TeamColumn::BudgetResetAt),
        "blocked" => Some(TeamColumn::Blocked),
        "router_settings" => Some(TeamColumn::RouterSettings),
        "team_member_permissions" => Some(TeamColumn::TeamMemberPermissions),
        "access_group_ids" => Some(TeamColumn::AccessGroupIds),
        "policies" => Some(TeamColumn::Policies),
        "default_team_member_models" => Some(TeamColumn::DefaultTeamMemberModels),
        "budget_limits" => Some(TeamColumn::BudgetLimits),
        "model_id" => Some(TeamColumn::ModelId),
        "model_max_budget" => Some(TeamColumn::ModelMaxBudget),
        "model_spend" => Some(TeamColumn::ModelSpend),
        _ => None,
    }
}

// The team update's columns from the already jsonified key-value map; a leftover metadata-only key fails like Prisma's unknown argument.
pub fn team_write_values(
    updated_kv: &BTreeMap<String, JsonData>,
) -> Result<BTreeMap<TeamColumn, TokenValue>, TeamUpdateError> {
    let mut payload = BTreeMap::new();
    for (name, value) in updated_kv {
        let Some(column) = column_of(name) else {
            return Err(TeamUpdateError::plain(format!(
                "Unknown argument `{name}` for the team update"
            )));
        };
        payload.insert(column, token_for(column, value, name)?);
    }
    Ok(payload)
}
