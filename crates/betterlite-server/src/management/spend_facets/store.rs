use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::list_api::problem::escape_like;
use chrono::{DateTime, Utc};
use tokio_postgres::types::{ToSql, Type};

use super::query::Column;
use super::scope::Visibility;

// the source reads at most ten thousand recent rows before DISTINCT, on the same index order
const SCAN_CAP: i64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FacetQuery {
    pub column: Column,
    pub window: super::query::Window,
    pub pattern: Option<String>,
    pub visibility: Visibility,
    pub page: u64,
    pub page_size: u64,
}

#[async_trait]
pub trait FacetStore: Send + Sync {
    async fn facet_values(&self, query: &FacetQuery) -> Result<Vec<String>, DbError>;
}

pub struct PostgresFacetStore {
    pub store: Arc<PostgresStore>,
}

#[async_trait]
impl FacetStore for PostgresFacetStore {
    async fn facet_values(&self, query: &FacetQuery) -> Result<Vec<String>, DbError> {
        let built = build_query(query);
        let client = self.store.session().await?;
        let types: Vec<Type> = built.params.iter().map(FacetParam::sql_type).collect();
        let bound: Vec<&(dyn ToSql + Sync)> = built.params.iter().map(FacetParam::bind).collect();
        let statement = client
            .prepare_typed(&built.sql, &types)
            .await
            .map_err(backend)?;
        let rows = client.query(&statement, &bound).await.map_err(backend)?;
        let mut values = Vec::with_capacity(rows.len());
        for row in &rows {
            values.push(row.try_get(0).map_err(backend)?);
        }
        Ok(values)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltQuery {
    pub sql: String,
    pub params: Vec<FacetParam>,
}

// one positional value; the type is declared to the driver, so it never guesses
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FacetParam {
    Timestamp(DateTime<Utc>),
    Text(String),
    Texts(Vec<String>),
    Integer(i64),
}

impl FacetParam {
    pub(super) const fn sql_type(&self) -> Type {
        match self {
            Self::Timestamp(_) => Type::TIMESTAMPTZ,
            Self::Text(_) => Type::TEXT,
            Self::Texts(_) => Type::TEXT_ARRAY,
            Self::Integer(_) => Type::INT8,
        }
    }

    pub(super) fn bind(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Timestamp(value) => value,
            Self::Text(value) => value,
            Self::Texts(values) => values,
            Self::Integer(value) => value,
        }
    }
}

pub(super) fn build_query(query: &FacetQuery) -> BuiltQuery {
    let column = query.column.sql();
    let mut params = vec![
        FacetParam::Timestamp(query.window.start),
        FacetParam::Timestamp(query.window.end),
    ];
    let mut where_parts = vec![
        "\"startTime\" >= ($1::timestamptz AT TIME ZONE 'UTC')".to_owned(),
        "\"startTime\" <= ($2::timestamptz AT TIME ZONE 'UTC')".to_owned(),
        format!("{column} IS NOT NULL"),
        format!("{column} != ''"),
    ];
    if let Some(pattern) = query.pattern.as_deref().filter(|value| !value.is_empty()) {
        let index = params.len().saturating_add(1);
        where_parts.push(format!("{column} ILIKE ${index} ESCAPE '\\'"));
        params.push(FacetParam::Text(format!("%{}%", escape_like(pattern))));
    }
    let (scope_clause, scope_params) =
        scope_clause(&query.visibility, params.len().saturating_add(1));
    if let Some(clause) = scope_clause {
        where_parts.push(clause);
    }
    params.extend(scope_params);
    let cap_index = params.len().saturating_add(1);
    let fetch = i64::try_from(query.page_size.saturating_add(1)).unwrap_or(i64::MAX);
    let offset = native_offset(query.page, query.page_size).unwrap_or(i64::MAX);
    params.push(FacetParam::Integer(SCAN_CAP));
    params.push(FacetParam::Integer(fetch));
    params.push(FacetParam::Integer(offset));
    let sql = format!(
        "SELECT DISTINCT {column} FROM (SELECT {column} FROM \"LiteLLM_SpendLogs\" WHERE {} ORDER BY \"startTime\" DESC, request_id DESC LIMIT ${cap_index}) recent ORDER BY {column} ASC LIMIT ${} OFFSET ${}",
        where_parts.join(" AND "),
        cap_index.saturating_add(1),
        cap_index.saturating_add(2),
    );
    BuiltQuery { sql, params }
}

// LiteLLM binds (page - 1) * page_size as a bigint, so a page past that range fails its query
pub(super) fn native_offset(page: u64, page_size: u64) -> Option<i64> {
    let offset = page.saturating_sub(1).saturating_mul(page_size);
    i64::try_from(offset).ok()
}

// _spend_log_scope_clause: one text bind for every permitted team, and no bind at all for FALSE
fn scope_clause(visibility: &Visibility, next_index: usize) -> (Option<String>, Vec<FacetParam>) {
    let Visibility::Restricted { user_id, team_ids } = visibility else {
        return (None, Vec::new());
    };
    let mut parts = Vec::new();
    let mut params = Vec::new();
    let mut index = next_index;
    if let Some(user_id) = user_id {
        parts.push(format!("\"user\" = ${index}"));
        params.push(FacetParam::Text(user_id.clone()));
        index = index.saturating_add(1);
    }
    if !team_ids.is_empty() {
        parts.push(format!("team_id = ANY(${index}::text[])"));
        params.push(FacetParam::Texts(team_ids.clone()));
    }
    if parts.is_empty() {
        return (Some("FALSE".to_owned()), params);
    }
    (Some(format!("({})", parts.join(" OR "))), params)
}
