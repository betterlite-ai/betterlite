mod tests;

use std::collections::BTreeMap;
use std::convert::Infallible;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::columns::TokenSqlType;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::table_ops::columns::{TableColumn as _, TeamColumn};
use betterlite_db::team_repository::decoder::{
    JSON_ENCODED_TEAM_FIELDS, TeamRecord, decode_team_record,
};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use tokio_postgres::types::ToSql;

use super::error::TeamCreateError;

// find_unique with the model table included; the alias column is renamed to the relation's field name
pub(super) const REREAD_SQL: &str = r#"SELECT row_to_json(x)::text FROM (SELECT t.*, (SELECT (to_jsonb(m.*) - 'aliases') || jsonb_build_object('model_aliases', to_jsonb(m.*) -> 'aliases') FROM "LiteLLM_ModelTable" AS m WHERE m."id" = t."model_id") AS litellm_model_table FROM "LiteLLM_TeamTable" AS t WHERE t."team_id" = $1) x"#;

pub(super) const ORGANIZATION_SQL: &str = r#"SELECT row_to_json(x)::text FROM (SELECT o.*, (SELECT to_jsonb(b.*) FROM "LiteLLM_BudgetTable" AS b WHERE b."budget_id" = o."budget_id") AS litellm_budget_table FROM "LiteLLM_OrganizationTable" AS o WHERE o."organization_id" = $1) x"#;

pub(super) const TEAM_EXISTS_SQL: &str =
    r#"SELECT 1 FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;

pub(super) const ALIAS_INSERT_SQL: &str = r#"INSERT INTO "LiteLLM_ModelTable" ("aliases", "created_by", "updated_by") VALUES ($1::text::jsonb, $2, $3) RETURNING "id""#;

pub(super) enum WriteParameter {
    Text(Option<String>),
    Array(Option<Vec<String>>),
}

impl WriteParameter {
    pub(super) fn as_sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Text(value) => value,
            Self::Array(value) => value,
        }
    }
}

// The grant the caller asked the team's object permission to carry.
pub(super) fn mcp_servers_of(permission: Option<&JsonData>) -> Option<Vec<String>> {
    let Some(JsonData::Object(entries)) = permission else {
        return None;
    };
    let Some(JsonData::Array(servers)) = entries.get("mcp_servers") else {
        return None;
    };
    Some(
        servers
            .iter()
            .filter_map(|server| match server {
                JsonData::String(text) => Some(text.clone()),
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_) => None,
            })
            .collect(),
    )
}

pub(super) fn insert_statement(
    fields: &BTreeMap<String, JsonData>,
) -> Result<(String, Vec<WriteParameter>), TeamCreateError> {
    let mut names = Vec::with_capacity(fields.len());
    let mut slots = Vec::with_capacity(fields.len());
    let mut parameters = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        let column = column_for(name).ok_or_else(|| {
            TeamCreateError::Failure(format!("the team row has no column named {name}"))
        })?;
        let (parameter, cast) = encode(column, value)?;
        let (sql_name, _) = column.sql_definition();
        names.push(format!("\"{sql_name}\""));
        slots.push(format!("${}{cast}", parameters.len().saturating_add(1)));
        parameters.push(parameter);
    }
    let statement = format!(
        "INSERT INTO \"LiteLLM_TeamTable\" ({}) VALUES ({})",
        names.join(", "),
        slots.join(", ")
    );
    Ok((statement, parameters))
}

fn column_for(name: &str) -> Option<TeamColumn> {
    match name {
        "team_id" => Some(TeamColumn::TeamId),
        "team_alias" => Some(TeamColumn::TeamAlias),
        "organization_id" => Some(TeamColumn::OrganizationId),
        "object_permission_id" => Some(TeamColumn::ObjectPermissionId),
        "admins" => Some(TeamColumn::Admins),
        "members" => Some(TeamColumn::Members),
        "members_with_roles" => Some(TeamColumn::MembersWithRoles),
        "metadata" => Some(TeamColumn::Metadata),
        "max_budget" => Some(TeamColumn::MaxBudget),
        "soft_budget" => Some(TeamColumn::SoftBudget),
        "spend" => Some(TeamColumn::Spend),
        "models" => Some(TeamColumn::Models),
        "max_parallel_requests" => Some(TeamColumn::MaxParallelRequests),
        "tpm_limit" => Some(TeamColumn::TpmLimit),
        "rpm_limit" => Some(TeamColumn::RpmLimit),
        "tpd_limit" => Some(TeamColumn::TpdLimit),
        "budget_duration" => Some(TeamColumn::BudgetDuration),
        "budget_reset_at" => Some(TeamColumn::BudgetResetAt),
        "blocked" => Some(TeamColumn::Blocked),
        "created_at" => Some(TeamColumn::CreatedAt),
        "updated_at" => Some(TeamColumn::UpdatedAt),
        "model_spend" => Some(TeamColumn::ModelSpend),
        "model_max_budget" => Some(TeamColumn::ModelMaxBudget),
        "router_settings" => Some(TeamColumn::RouterSettings),
        "team_member_permissions" => Some(TeamColumn::TeamMemberPermissions),
        "access_group_ids" => Some(TeamColumn::AccessGroupIds),
        "policies" => Some(TeamColumn::Policies),
        "default_team_member_models" => Some(TeamColumn::DefaultTeamMemberModels),
        "budget_limits" => Some(TeamColumn::BudgetLimits),
        "model_id" => Some(TeamColumn::ModelId),
        "allow_team_guardrail_config" => Some(TeamColumn::AllowTeamGuardrailConfig),
        _ => None,
    }
}

fn encode(
    column: TeamColumn,
    value: &JsonData,
) -> Result<(WriteParameter, &'static str), TeamCreateError> {
    let (name, sql_type) = column.sql_definition();
    let cast = cast_text(sql_type);
    // the repository's JSON fields hold the serialized text as a JSON string, as Prisma stores json.dumps
    if JSON_ENCODED_TEAM_FIELDS.contains(&name)
        && matches!(value, JsonData::Object(_) | JsonData::Array(_))
    {
        let serialized = serde_json::to_string(value)
            .map_err(|error| TeamCreateError::Failure(error.to_string()))?;
        let quoted = serde_json::to_string(&JsonData::String(serialized))
            .map_err(|error| TeamCreateError::Failure(error.to_string()))?;
        return Ok((WriteParameter::Text(Some(quoted)), cast));
    }
    let parameter = match value {
        JsonData::String(text) => WriteParameter::Text(Some(text.clone())),
        JsonData::Bool(flag) => {
            WriteParameter::Text(Some(String::from(if *flag { "true" } else { "false" })))
        }
        JsonData::Number(number) => WriteParameter::Text(Some(number.to_string())),
        JsonData::Object(_) => WriteParameter::Text(Some(
            serde_json::to_string(value)
                .map_err(|error| TeamCreateError::Failure(error.to_string()))?,
        )),
        JsonData::Array(items) => WriteParameter::Array(Some(string_items(name, items)?)),
        JsonData::Null => null_parameter(sql_type),
    };
    Ok((parameter, cast))
}

fn string_items(name: &'static str, items: &[JsonData]) -> Result<Vec<String>, TeamCreateError> {
    items
        .iter()
        .map(|item| match item {
            JsonData::String(text) => Ok(text.clone()),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => Err(TeamCreateError::Failure(format!(
                "the team column {name} holds a value that is not text"
            ))),
        })
        .collect()
}

const fn null_parameter(sql_type: TokenSqlType) -> WriteParameter {
    match sql_type {
        TokenSqlType::TextArray => WriteParameter::Array(None),
        TokenSqlType::Text
        | TokenSqlType::Boolean
        | TokenSqlType::BigInt
        | TokenSqlType::DoublePrecision
        | TokenSqlType::Json
        | TokenSqlType::Timestamp => WriteParameter::Text(None),
    }
}

const fn cast_text(sql_type: TokenSqlType) -> &'static str {
    match sql_type {
        TokenSqlType::Text => "::text",
        TokenSqlType::Boolean => "::text::boolean",
        TokenSqlType::BigInt => "::text::bigint",
        TokenSqlType::DoublePrecision => "::text::double precision",
        TokenSqlType::Json => "::text::jsonb",
        TokenSqlType::Timestamp => "::text::timestamp",
        TokenSqlType::TextArray => "::text[]",
    }
}

pub(super) fn string_field(
    fields: &BTreeMap<String, JsonData>,
    name: &str,
) -> Result<String, TeamCreateError> {
    match fields.get(name) {
        Some(JsonData::String(text)) => Ok(text.clone()),
        None
        | Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        ) => Err(TeamCreateError::Failure(format!(
            "the team row needs a text {name}"
        ))),
    }
}

pub(super) async fn read_back(
    transaction: &deadpool_postgres::Transaction<'_>,
    team_id: &str,
) -> Result<LiteLLMTeamTable, TeamCreateError> {
    let rows = transaction
        .query(REREAD_SQL, &[&team_id])
        .await
        .map_err(backend::<Infallible>)?;
    let Some(row) = rows.first() else {
        return Err(TeamCreateError::Failure(String::from(
            "create returned no team row",
        )));
    };
    let stored: String = row.try_get(0).map_err(backend::<Infallible>)?;
    let record = TeamRecord::parse(stored.as_bytes())
        .map_err(|error| TeamCreateError::Failure(error.to_string()))?;
    decode_team_record(record.as_ref())
        .map_err(|error| TeamCreateError::Failure(error.to_string()))?
        .ok_or_else(|| TeamCreateError::Failure(String::from("create returned no team row")))
}
