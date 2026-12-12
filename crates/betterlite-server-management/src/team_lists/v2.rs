use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::team_repository::decoder::{
    JSON_ENCODED_TEAM_FIELDS, TeamRecord, TeamRecordError,
};
use betterlite_db::team_rows::decoder::parse_data;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use crate::key_query_plan::sql::{RenderedQuery, SqlValue};
use crate::team_list_query::TeamListQueryError;
use crate::team_list_query::access::{V2Access, enforce_v2_access};
use crate::team_list_query::conditions::{TeamListScope, build_where_conditions};
use crate::team_list_query::read::key_counts_by_team;
// ast-grep-ignore: no-long-names - LiteLLM's name, defined in team_list_query::response
use crate::team_list_query::response::convert_teams_to_response_models as to_entries;
use crate::team_list_query::sql::render_where;
use crate::team_request_contracts::team_list::{TeamListEntry, TeamListResponse};

use self::access_groups::enrich_access_groups;
use super::params::V2Params;
use super::{TEAM_FLOAT_FIELDS, TeamListError, normalize_prisma_row, team_session};

const LIVE_TABLE: &str = "LiteLLM_TeamTable";
const DELETED_TABLE: &str = "LiteLLM_DeletedTeamTable";

#[derive(Debug, Clone, Copy)]
enum SortColumn {
    TeamId,
    TeamAlias,
    CreatedAt,
}

impl SortColumn {
    const fn wire(self) -> &'static str {
        match self {
            Self::TeamId => "team_id",
            Self::TeamAlias => "team_alias",
            Self::CreatedAt => "created_at",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Sort {
    column: SortColumn,
    direction: &'static str,
}

pub async fn list_team_v2(
    lookup: &UserLookup,
    caller: &UserAPIKeyAuth,
    client: PrismaClient<'_>,
    params: &V2Params,
) -> Result<TeamListResponse, TeamListError> {
    let access = enforce_v2_access(
        lookup,
        caller,
        params.user_id.as_deref(),
        params.organization_id.as_deref(),
    )
    .await?;
    if params
        .status
        .as_deref()
        .is_some_and(|status| status != "deleted")
    {
        return Err(TeamListError::InvalidStatus);
    }
    let use_deleted_table = params.status.as_deref() == Some("deleted");
    let Some((teams, total)) =
        read_page(lookup, client, params, &access, use_deleted_table).await?
    else {
        return Ok(sentinel(params));
    };
    // FastAPI's ge=1 already rejected a zero page size; the guard keeps the division total
    let page_size = params.page_size.max(1);
    let padded = total.saturating_add(page_size.saturating_sub(1));
    Ok(TeamListResponse {
        teams,
        total,
        page: params.page,
        page_size: params.page_size,
        total_pages: padded.checked_div(page_size).unwrap_or(i64::MAX),
    })
}

async fn read_page(
    lookup: &UserLookup,
    client: PrismaClient<'_>,
    params: &V2Params,
    access: &V2Access,
    use_deleted_table: bool,
) -> Result<Option<(Vec<TeamListEntry>, i64)>, TeamListQueryError> {
    let page_size = params.page_size.max(1);
    let scope = TeamListScope {
        org_admin_org_ids: access.org_admin_org_ids.as_deref(),
        own_team_ids: &access.own_team_ids,
    };
    // the access check injects the caller's own user_id for a regular user, and the filter uses it
    let mut filters = params.filters(use_deleted_table);
    filters.user_id = access.user_id.clone();
    let Some(clause) = build_where_conditions(lookup, &filters, scope).await? else {
        return Ok(None);
    };
    let rendered = render_where(&clause);
    let mut values = rendered.params.clone();
    values.push(SqlValue::BigInt(
        params.page.saturating_sub(1).saturating_mul(page_size),
    ));
    values.push(SqlValue::BigInt(page_size));
    let page_sql = page_sql(&rendered, sort_of(params), use_deleted_table);
    let count_sql = count_sql(&rendered, use_deleted_table);
    let (records, total) =
        read_page_and_total(client, &page_sql, &values, &count_sql, &rendered.params).await?;
    let teams = enrich_page(client, records, use_deleted_table).await?;
    Ok(Some((teams, total)))
}

async fn enrich_page(
    client: PrismaClient<'_>,
    records: Vec<TeamRecord>,
    use_deleted_table: bool,
) -> Result<Vec<TeamListEntry>, TeamListQueryError> {
    let counts = if use_deleted_table {
        None
    } else {
        Some(key_counts_by_team(Some(client), &records).await?)
    };
    let mut teams = to_entries(&records, use_deleted_table, counts.as_ref())?;
    if !use_deleted_table {
        enrich_access_groups(client, &mut teams).await?;
    }
    Ok(teams)
}

// _build_team_list_where_conditions answered None: no query runs and the page echoes the request
const fn sentinel(params: &V2Params) -> TeamListResponse {
    TeamListResponse {
        teams: Vec::new(),
        total: 0,
        page: params.page,
        page_size: params.page_size,
        total_pages: 0,
    }
}

fn sort_of(params: &V2Params) -> Sort {
    let column = match params.sort_by.as_deref() {
        Some("team_id") => Some(SortColumn::TeamId),
        Some("team_alias") => Some(SortColumn::TeamAlias),
        Some("created_at") => Some(SortColumn::CreatedAt),
        Some(_) | None => None,
    };
    column.map_or(
        Sort {
            column: SortColumn::CreatedAt,
            direction: "desc",
        },
        |wanted| Sort {
            column: wanted,
            direction: direction_of(&params.sort_order),
        },
    )
}

// sort_order.lower() not in ["asc", "desc"] falls back to asc
fn direction_of(sort_order: &str) -> &'static str {
    if sort_order.to_lowercase() == "desc" {
        return "desc";
    }
    "asc"
}

const fn table_of(use_deleted_table: bool) -> &'static str {
    if use_deleted_table {
        return DELETED_TABLE;
    }
    LIVE_TABLE
}

fn page_sql(rendered: &RenderedQuery, sort: Sort, use_deleted_table: bool) -> String {
    let offset_index = rendered.params.len().saturating_add(1);
    let limit_index = rendered.params.len().saturating_add(2);
    let column = sort.column.wire();
    let direction = sort.direction;
    let predicate = &rendered.sql;
    if use_deleted_table {
        // LiteLLM_DeletedTeamTable has no litellm_model_table relation
        return format!(
            "SELECT row_to_json(t)::text FROM \"{DELETED_TABLE}\" t WHERE {predicate} ORDER BY t.\"{column}\" {direction} OFFSET ${offset_index} LIMIT ${limit_index}"
        );
    }
    format!(
        "SELECT row_to_json(x)::text FROM (SELECT t.*, to_jsonb(m.*) AS litellm_model_table FROM \"{LIVE_TABLE}\" t LEFT JOIN \"LiteLLM_ModelTable\" m ON t.\"model_id\" = m.\"id\" WHERE {predicate} ORDER BY t.\"{column}\" {direction} OFFSET ${offset_index} LIMIT ${limit_index}) x"
    )
}

fn count_sql(rendered: &RenderedQuery, use_deleted_table: bool) -> String {
    let table = table_of(use_deleted_table);
    let predicate = &rendered.sql;
    format!("SELECT count(*) FROM \"{table}\" t WHERE {predicate}")
}

async fn read_page_and_total(
    client: PrismaClient<'_>,
    page_sql: &str,
    page_values: &[SqlValue],
    count_sql: &str,
    count_values: &[SqlValue],
) -> Result<(Vec<TeamRecord>, i64), TeamListQueryError> {
    let session = team_session(client).await?;
    let page_bound: Vec<&(dyn ToSql + Sync)> = page_values.iter().map(SqlValue::bind).collect();
    let rows = session
        .query(page_sql, &page_bound)
        .await
        .map_err(backend)?;
    let records = records_of(&rows)?;
    let count_bound: Vec<&(dyn ToSql + Sync)> = count_values.iter().map(SqlValue::bind).collect();
    let row = session
        .query_one(count_sql, &count_bound)
        .await
        .map_err(backend)?;
    let total = row.try_get(0).map_err(backend)?;
    Ok((records, total))
}

fn records_of(rows: &[Row]) -> Result<Vec<TeamRecord>, TeamListQueryError> {
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let text: String = row.try_get(0).map_err(backend)?;
        let mut record = TeamRecord::parse(text.as_bytes())?.ok_or(TeamRecordError::NotAnObject)?;
        // Creation and archival can store JSON text in JSONB. Decode before counting members
        // or validating a deleted row, keeping the deletion audit columns intact.
        for name in JSON_ENCODED_TEAM_FIELDS {
            let Some(value) = record.fields.get_mut(name) else {
                continue;
            };
            if let JsonData::String(encoded) = value {
                *value =
                    parse_data(encoded.as_bytes()).map_err(|source| TeamRecordError::Field {
                        field: name.to_owned(),
                        source,
                    })?;
            }
        }
        normalize_prisma_row(&mut record, &TEAM_FLOAT_FIELDS);
        records.push(record);
    }
    Ok(records)
}

mod access_groups;
