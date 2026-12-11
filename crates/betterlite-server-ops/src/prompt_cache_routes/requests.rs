pub mod query;
pub mod rows;
mod sql;
#[path = "requests/sql/tests.rs"]
mod sql_tests;
mod tests;

use self::{
    query::{RequestsQuery, decode_requests_query},
    rows::{PromptCachingRequest, Row, map_row},
};
use super::error::RouteError;
use async_trait::async_trait;
use axum::{
    Json,
    extract::{Extension, RawQuery, State},
};
use betterlite_db::postgres_store::{errors::DbError, rows::Query};
use betterlite_models::savings_pricing::context::SavingsPricingContext;
use betterlite_server_base::{
    auth_context::AuthContext, management_guards::caller::caller_has_admin_view,
};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use serde::Serialize;
use std::sync::Arc;

// The parent supplies B1726's query_raw_rows; this crate cannot depend back on betterlite-server.
#[async_trait]
pub trait RawRows: Send + Sync {
    async fn query(&self, query: &Query<'_>) -> Result<Vec<String>, DbError>;
}

pub struct RequestsState<C> {
    pub database: Option<Arc<dyn RawRows>>,
    pub pricing: C,
    pub timezones: TimeZoneDatabase,
}

#[derive(Debug, Serialize)]
pub struct RequestCursor {
    pub start_time: DateTime<Utc>,
    pub request_id: String,
}

#[derive(Debug, Serialize)]
pub struct PromptCachingRequestsResponse {
    pub requests: Vec<PromptCachingRequest>,
    pub page_size: u16,
    pub has_more: bool,
    pub next_cursor: Option<RequestCursor>,
}

pub(super) async fn handle<C>(
    State(state): State<Arc<RequestsState<C>>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw): RawQuery,
) -> Result<Json<PromptCachingRequestsResponse>, RouteError>
where
    C: SavingsPricingContext,
{
    let Some(Extension(context)) = caller else {
        return Err(RouteError::Unauthenticated);
    };
    let query = decode_requests_query(raw.as_deref().unwrap_or_default().as_bytes())?;
    validate(
        &query,
        caller_has_admin_view(&context.principal),
        state.database.as_deref(),
    )?;
    let database = state.database.as_deref().ok_or(RouteError::NoDatabase)?;
    let texts = fetch(database, &query).await?;
    let rows = texts
        .iter()
        .map(|text| serde_json::from_str(text))
        .collect::<Result<Vec<Row>, _>>()?;
    Ok(Json(page(rows, &query, &state).await?))
}

pub(super) fn validate(
    query: &RequestsQuery,
    admin: bool,
    database: Option<&dyn RawRows>,
) -> Result<(), RouteError> {
    if !admin {
        return Err(RouteError::Forbidden);
    }
    if query.cursor_start_time.is_some() != query.cursor_request_id.is_some() {
        return Err(RouteError::CursorPair);
    }
    if database.is_none() {
        return Err(RouteError::NoDatabase);
    }
    if query.end_date < query.start_date {
        return Err(RouteError::DateOrder);
    }
    Ok(())
}

async fn fetch(database: &dyn RawRows, input: &RequestsQuery) -> Result<Vec<String>, DbError> {
    let start = input.start_date.to_rfc3339();
    let end = input.end_date.to_rfc3339();
    let limit = i32::from(input.page_size).saturating_add(1);
    let cursor = input.cursor_start_time.map(|time| time.to_rfc3339());
    let sql = sql::statement(input.filter);
    let query = Query {
        sql: &sql,
        parameters: vec![&start, &end, &limit, &cursor, &input.cursor_request_id],
    };
    database.query(&query).await
}

async fn page<C>(
    rows: Vec<Row>,
    query: &RequestsQuery,
    state: &RequestsState<C>,
) -> Result<PromptCachingRequestsResponse, RouteError>
where
    C: SavingsPricingContext,
{
    let has_more = rows.len() > usize::from(query.page_size);
    let mut requests = Vec::new();
    for row in rows.into_iter().take(usize::from(query.page_size)) {
        requests.push(map_row(row, &state.pricing, &state.timezones).await?);
    }
    let next_cursor = requests
        .last()
        .filter(|_last| has_more)
        .map(|last| RequestCursor {
            start_time: last.start_time,
            request_id: last.request_id.clone(),
        });
    Ok(PromptCachingRequestsResponse {
        requests,
        page_size: query.page_size,
        has_more,
        next_cursor,
    })
}
