use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError, decode_team_record};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use tokio_postgres::types::ToSql;

use crate::key_query_plan::sql::SqlValue;
use crate::team_list_query::conditions::{TeamListColumn, TeamListWhere, TeamListWhereClause};
use crate::team_list_query::sql::render_where;

use super::UiError;
use super::params::{UiParams, skip};

// the response_model=list[LiteLLM_TeamTable] validation each stored row goes through
pub async fn ui_view_teams(
    client: PrismaClient<'_>,
    params: &UiParams,
) -> Result<Vec<LiteLLMTeamTable>, UiError> {
    let rendered = render_where(&ui_where(params));
    let page_size = params.page_size.max(1);
    let mut values = rendered.params.clone();
    values.push(SqlValue::BigInt(skip(params.page, page_size)));
    values.push(SqlValue::BigInt(page_size));
    let offset_index = values.len() - 1;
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
        let record = TeamRecord::parse(text.as_bytes())
            .map_err(UiError::Record)?
            .ok_or(TeamRecordError::NotAnObject)
            .map_err(UiError::Record)?;
        match decode_team_record(Some(&record)).map_err(UiError::Record)? {
            Some(team) => teams.push(team),
            None => return Err(UiError::Record(TeamRecordError::NotAnObject)),
        }
    }
    Ok(teams)
}

// Prisma's contains with mode insensitive, added only for a truthy filter; both entries AND
fn ui_where(params: &UiParams) -> TeamListWhereClause {
    let mut clause = TeamListWhereClause::new();
    if let Some(team_id) = params.team_id.as_deref().filter(|value| !value.is_empty()) {
        clause.push(TeamListWhere::ContainsInsensitive(
            TeamListColumn::TeamId,
            team_id.to_owned(),
        ));
    }
    if let Some(team_alias) = params
        .team_alias
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        clause.push(TeamListWhere::ContainsInsensitive(
            TeamListColumn::TeamAlias,
            team_alias.to_owned(),
        ));
    }
    clause
}
