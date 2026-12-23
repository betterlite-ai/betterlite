use betterlite_db::budget_permission_rows::JsonData;

use super::Row;
use super::encoding::{put_integer, put_text};
use super::generation::Computed;
use super::input::GenerateKeyInput;

// Every field of the source's user_data dict, including the nulls, since they clear an existing row's value.
pub(super) fn user_data(input: &GenerateKeyInput, computed: &Computed) -> Row {
    let mut data = Row::new();
    data.insert("max_budget".to_owned(), computed.max_budget.clone());
    put_text(&mut data, "user_email", input.user_email.as_deref());
    put_text(&mut data, "user_id", input.user_id.as_deref());
    put_text(&mut data, "user_alias", input.user_alias.as_deref());
    put_text(&mut data, "team_id", input.team_id.as_deref());
    put_text(
        &mut data,
        "organization_id",
        input.organization_id.as_deref(),
    );
    put_text(&mut data, "user_role", input.user_role.as_deref());
    data.insert("spend".to_owned(), computed.spend.clone());
    data.insert(
        "models".to_owned(),
        JsonData::Array(input.models.iter().cloned().map(JsonData::String).collect()),
    );
    data.insert("metadata".to_owned(), computed.metadata.clone());
    user_limits(input, computed, &mut data);
    data
}

fn user_limits(input: &GenerateKeyInput, computed: &Computed, data: &mut Row) {
    put_integer(data, "max_parallel_requests", input.max_parallel_requests);
    put_integer(data, "tpm_limit", input.tpm_limit);
    put_integer(data, "rpm_limit", input.rpm_limit);
    put_text(data, "budget_duration", input.budget_duration.as_deref());
    data.insert("budget_reset_at".to_owned(), computed.reset_at.clone());
    data.insert(
        "allowed_cache_controls".to_owned(),
        JsonData::Array(input.allowed_cache_controls.clone()),
    );
    put_text(data, "sso_user_id", input.sso_user_id.as_deref());
    put_text(
        data,
        "object_permission_id",
        input.object_permission_id.as_deref(),
    );
    if let Some(teams) = &input.teams {
        data.insert(
            "teams".to_owned(),
            JsonData::Array(teams.iter().cloned().map(JsonData::String).collect()),
        );
    }
    // The empty default would clear an existing user's budgets, so only a populated map is written.
    if let Some(budgets) = input.model_max_budget.0.as_ref()
        && !budgets.is_empty()
    {
        data.insert(
            "model_max_budget".to_owned(),
            computed.model_max_budget.clone(),
        );
    }
}

pub(super) fn key_data(input: &GenerateKeyInput, computed: &Computed) -> Row {
    let mut data = Row::new();
    data.insert("token".to_owned(), JsonData::String(computed.token.clone()));
    put_text(&mut data, "key_alias", input.key_alias.as_deref());
    data.insert("expires".to_owned(), computed.expires.clone());
    data.insert(
        "models".to_owned(),
        JsonData::Array(input.models.iter().cloned().map(JsonData::String).collect()),
    );
    data.insert("aliases".to_owned(), computed.aliases.clone());
    data.insert("config".to_owned(), computed.config.clone());
    data.insert("spend".to_owned(), computed.spend.clone());
    data.insert("max_budget".to_owned(), computed.key_max_budget.clone());
    put_text(&mut data, "user_id", input.user_id.as_deref());
    put_text(&mut data, "team_id", input.team_id.as_deref());
    put_text(&mut data, "agent_id", input.agent_id.as_deref());
    put_text(&mut data, "project_id", input.project_id.as_deref());
    put_integer(
        &mut data,
        "max_parallel_requests",
        input.max_parallel_requests,
    );
    data.insert("metadata".to_owned(), computed.metadata.clone());
    put_integer(&mut data, "tpm_limit", input.tpm_limit);
    put_integer(&mut data, "rpm_limit", input.rpm_limit);
    put_integer(&mut data, "tpd_limit", input.tpd_limit);
    put_text(
        &mut data,
        "budget_duration",
        input.key_budget_duration.as_deref(),
    );
    data.insert("budget_reset_at".to_owned(), computed.key_reset_at.clone());
    data.insert(
        "allowed_cache_controls".to_owned(),
        JsonData::Array(input.allowed_cache_controls.clone()),
    );
    key_options(input, computed, &mut data);
    data
}

fn key_options(input: &GenerateKeyInput, computed: &Computed, data: &mut Row) {
    data.insert("permissions".to_owned(), computed.permissions.clone());
    data.insert(
        "model_max_budget".to_owned(),
        computed.model_max_budget.clone(),
    );
    data.insert(
        "budget_fallbacks".to_owned(),
        computed.budget_fallbacks.clone(),
    );
    put_text(data, "organization_id", input.organization_id.as_deref());
    put_text(data, "budget_id", input.budget_id.as_deref());
    data.insert(
        "blocked".to_owned(),
        input.blocked.map_or(JsonData::Null, JsonData::Bool),
    );
    data.insert("budget_limits".to_owned(), computed.budget_limits.clone());
    put_text(data, "created_by", input.created_by.as_deref());
    put_text(data, "updated_by", input.updated_by.as_deref());
    put_text(data, "key_type", input.key_type.as_deref());
    put_text(
        data,
        "object_permission_id",
        input.object_permission_id.as_deref(),
    );
    data.insert("router_settings".to_owned(), computed.router.clone());
    key_lists(input, data);
}

// an unset list input is stored as an empty array, matching the source's `or []` defaults
fn key_lists(input: &GenerateKeyInput, data: &mut Row) {
    data.insert(
        "allowed_routes".to_owned(),
        JsonData::Array(
            input
                .allowed_routes
                .iter()
                .cloned()
                .map(JsonData::String)
                .collect(),
        ),
    );
    data.insert(
        "access_group_ids".to_owned(),
        input
            .access_group_ids
            .as_deref()
            .map_or(JsonData::Array(Vec::new()), |ids| {
                JsonData::Array(ids.iter().cloned().map(JsonData::String).collect())
            }),
    );
}
