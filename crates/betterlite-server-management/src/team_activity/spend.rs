use std::collections::BTreeMap;

use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Serialize;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use crate::team_activity::error::TeamActivityError;
use crate::team_activity::scope::TeamDailyActivityScope;

// _team_user_spend_sql: dates bind as $1/$2, team ids from $3, and the restricted caller last
#[must_use]
pub fn team_user_spend_sql(team_count: usize, restrict_to_user: bool) -> String {
    let mut placeholders = String::new();
    for index in 0..team_count {
        if index > 0 {
            placeholders.push_str(", ");
        }
        placeholders.push('$');
        placeholders.push_str(&index.saturating_add(3).to_string());
    }
    let user_clause = if restrict_to_user {
        format!(" AND sl.\"user\" = ${}", team_count.saturating_add(3))
    } else {
        String::new()
    };
    format!(
        "SELECT \
             sl.team_id, sl.\"user\" AS user_id, u.user_email, u.user_alias, \
             SUM(sl.spend)::float AS spend, \
             SUM(sl.prompt_tokens)::bigint AS prompt_tokens, \
             SUM(sl.completion_tokens)::bigint AS completion_tokens, \
             SUM(sl.total_tokens)::bigint AS total_tokens, \
             COUNT(*)::bigint AS api_requests, \
             COUNT(*) FILTER (WHERE sl.status IS DISTINCT FROM 'failure')::bigint AS successful_requests, \
             COUNT(*) FILTER (WHERE sl.status = 'failure')::bigint AS failed_requests \
         FROM \"LiteLLM_SpendLogs\" sl \
         LEFT JOIN \"LiteLLM_UserTable\" u ON u.user_id = sl.\"user\" \
         WHERE sl.\"startTime\" >= $1::text::timestamp \
             AND sl.\"startTime\" < $2::text::timestamp + INTERVAL '1 day' \
             AND sl.team_id IN ({placeholders}){user_clause} \
         GROUP BY sl.team_id, sl.\"user\", u.user_email, u.user_alias \
         ORDER BY spend DESC, sl.team_id, sl.\"user\""
    )
}

// _TeamUserSpendDbRow
#[derive(Debug, Clone, PartialEq)]
pub struct TeamUserSpendDbRow {
    pub team_id: String,
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub user_alias: Option<String>,
    pub spend: f64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub api_requests: i64,
    pub successful_requests: i64,
    pub failed_requests: i64,
}

// TeamUserSpendRow
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TeamUserSpendRow {
    pub team_id: String,
    pub team_alias: Option<String>,
    pub user_id: String,
    pub user_email: Option<String>,
    pub user_alias: Option<String>,
    pub spend: f64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub api_requests: i64,
    pub successful_requests: i64,
    pub failed_requests: i64,
}

// TeamUserSpendResponse; an empty resolved team list keeps the request's own date strings
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TeamUserSpendResponse {
    pub start_date: String,
    pub end_date: String,
    pub results: Vec<TeamUserSpendRow>,
}

// _team_alias_or_none: only a metadata value that really is a string becomes the alias
#[must_use]
pub fn team_alias_or_none(metadata: Option<&IndexMap<String, Json>>) -> Option<String> {
    match metadata.and_then(|fields| fields.get("team_alias")) {
        Some(Json::Text(alias)) => Some(alias.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn decode_row(row: &Row) -> Result<TeamUserSpendDbRow, TeamActivityError> {
    Ok(TeamUserSpendDbRow {
        team_id: row
            .try_get(0)
            .map_err(|error| TeamActivityError::internal(&error))?,
        user_id: row
            .try_get(1)
            .map_err(|error| TeamActivityError::internal(&error))?,
        user_email: row
            .try_get(2)
            .map_err(|error| TeamActivityError::internal(&error))?,
        user_alias: row
            .try_get(3)
            .map_err(|error| TeamActivityError::internal(&error))?,
        spend: row
            .try_get(4)
            .map_err(|error| TeamActivityError::internal(&error))?,
        prompt_tokens: row
            .try_get(5)
            .map_err(|error| TeamActivityError::internal(&error))?,
        completion_tokens: row
            .try_get(6)
            .map_err(|error| TeamActivityError::internal(&error))?,
        total_tokens: row
            .try_get(7)
            .map_err(|error| TeamActivityError::internal(&error))?,
        api_requests: row
            .try_get(8)
            .map_err(|error| TeamActivityError::internal(&error))?,
        successful_requests: row
            .try_get(9)
            .map_err(|error| TeamActivityError::internal(&error))?,
        failed_requests: row
            .try_get(10)
            .map_err(|error| TeamActivityError::internal(&error))?,
    })
}

// the per-user rows, with the user filter only when the scope narrowed the caller to their own row
pub async fn read_team_user_spend(
    store: &PostgresStore,
    start_date: &str,
    end_date: &str,
    team_ids: &[String],
    own_user_id: Option<&str>,
) -> Result<Vec<TeamUserSpendDbRow>, TeamActivityError> {
    let session = store
        .session()
        .await
        .map_err(|error| TeamActivityError::internal(&error))?;
    let sql = team_user_spend_sql(team_ids.len(), own_user_id.is_some());
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&start_date, &end_date];
    for team_id in team_ids {
        params.push(team_id);
    }
    if let Some(user_id) = own_user_id {
        params.push(&user_id);
    }
    let rows = session
        .query(sql.as_str(), &params)
        .await
        .map_err(|error| TeamActivityError::internal(&error))?;
    rows.iter().map(decode_row).collect()
}

#[must_use]
pub fn spend_rows_response(
    metadata: &BTreeMap<String, IndexMap<String, Json>>,
    start_date: &str,
    end_date: &str,
    rows: &[TeamUserSpendDbRow],
) -> TeamUserSpendResponse {
    let results = rows
        .iter()
        .map(|row| TeamUserSpendRow {
            team_id: row.team_id.clone(),
            team_alias: team_alias_or_none(metadata.get(&row.team_id)),
            user_id: row.user_id.clone().unwrap_or_default(),
            user_email: row.user_email.clone(),
            user_alias: row.user_alias.clone(),
            spend: row.spend,
            prompt_tokens: row.prompt_tokens,
            completion_tokens: row.completion_tokens,
            total_tokens: row.total_tokens,
            api_requests: row.api_requests,
            successful_requests: row.successful_requests,
            failed_requests: row.failed_requests,
        })
        .collect();
    TeamUserSpendResponse {
        start_date: start_date.to_owned(),
        end_date: end_date.to_owned(),
        results,
    }
}

// get_team_spend_by_user after the scope: an empty team list answers without touching the database
pub async fn team_user_spend_response(
    store: &PostgresStore,
    scope: &TeamDailyActivityScope,
    start_date: &str,
    end_date: &str,
    caller_user_id: &str,
) -> Result<TeamUserSpendResponse, TeamActivityError> {
    let Some(team_ids) = scope.team_ids.as_ref().filter(|ids| !ids.is_empty()) else {
        return Ok(TeamUserSpendResponse {
            start_date: start_date.to_owned(),
            end_date: end_date.to_owned(),
            results: Vec::new(),
        });
    };
    let own_user_id = if scope.api_key_filter.is_some() {
        Some(caller_user_id)
    } else {
        None
    };
    let rows = read_team_user_spend(store, start_date, end_date, team_ids, own_user_id).await?;
    Ok(spend_rows_response(
        &scope.team_alias_metadata,
        start_date,
        end_date,
        &rows,
    ))
}
