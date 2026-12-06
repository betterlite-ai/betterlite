use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError};
use serde_json::Number;
use tokio_postgres::types::ToSql;

use crate::key_query_plan::sql::SqlValue;
use crate::team_list_query::conditions::{TeamListColumn, TeamListWhere, TeamListWhereClause};
use crate::team_list_query::sql::render_where;

use super::UiError;
use super::params::UiParams;

// the relations the generated Prisma model dumps as null when the query did not include them
const UI_RELATION_FIELDS: [&str; 4] = [
    "litellm_organization_table",
    "litellm_model_table",
    "object_permission",
    "projects",
];
// Prisma hands Float columns to Python as floats, so the response writes 0.0 where jsonb writes 0
const UI_FLOAT_FIELDS: [&str; 3] = ["spend", "max_budget", "soft_budget"];
// the generated Prisma model validates a NULL required list into an empty list
const UI_REQUIRED_LIST_FIELDS: [&str; 7] = [
    "admins",
    "members",
    "models",
    "team_member_permissions",
    "access_group_ids",
    "policies",
    "default_team_member_models",
];

// ui_view_teams returns the stored rows; FastAPI serializes the generated Prisma model with its relations null and Float columns as floats
pub async fn ui_view_teams(
    client: PrismaClient<'_>,
    params: &UiParams,
) -> Result<Vec<TeamRecord>, UiError> {
    let rendered = render_where(&ui_where(params));
    let page_size = params.page_size.max(1);
    let mut values = rendered.params.clone();
    values.push(SqlValue::BigInt(
        params.page.saturating_sub(1).saturating_mul(page_size),
    ));
    values.push(SqlValue::BigInt(page_size));
    let offset_index = values.len().saturating_sub(1);
    let limit_index = values.len();
    let predicate = &rendered.sql;
    let sql = format!(
        "SELECT row_to_json(t)::text FROM \"LiteLLM_TeamTable\" t WHERE {predicate} ORDER BY t.\"created_at\" DESC OFFSET ${offset_index} LIMIT ${limit_index}"
    );
    let bound: Vec<&(dyn ToSql + Sync)> = values.iter().map(SqlValue::bind).collect();
    let session = client.writer.session().await?;
    let rows = session.query(&sql, &bound).await.map_err(backend)?;
    let mut teams = Vec::with_capacity(rows.len());
    for row in &rows {
        let text: String = row.try_get(0).map_err(backend)?;
        teams.push(prisma_team_row(text.as_bytes())?);
    }
    Ok(teams)
}

fn prisma_team_row(bytes: &[u8]) -> Result<TeamRecord, UiError> {
    let mut record = TeamRecord::parse(bytes)
        .map_err(UiError::Record)?
        .ok_or(TeamRecordError::NotAnObject)
        .map_err(UiError::Record)?;
    for name in UI_FLOAT_FIELDS {
        let Some(JsonData::Number(number)) = record.fields.get_mut(name) else {
            continue;
        };
        let Some(float) = number.as_f64().and_then(Number::from_f64) else {
            continue;
        };
        *number = float;
    }
    for name in UI_REQUIRED_LIST_FIELDS {
        let Some(value) = record.fields.get_mut(name) else {
            continue;
        };
        if matches!(value, JsonData::Null) {
            *value = JsonData::Array(Vec::new());
        }
    }
    for name in UI_RELATION_FIELDS {
        record
            .fields
            .entry(String::from(name))
            .or_insert(JsonData::Null);
    }
    Ok(record)
}

// Prisma's contains with mode insensitive, added only for a truthy filter; both entries AND
fn ui_where(params: &UiParams) -> TeamListWhereClause {
    let mut clause = TeamListWhereClause::new();
    let filters = [
        (TeamListColumn::TeamId, params.team_id.as_deref()),
        (TeamListColumn::TeamAlias, params.team_alias.as_deref()),
    ];
    for (column, filter) in filters {
        let Some(value) = filter else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        clause.push(TeamListWhere::ContainsInsensitive(column, value.to_owned()));
    }
    clause
}
