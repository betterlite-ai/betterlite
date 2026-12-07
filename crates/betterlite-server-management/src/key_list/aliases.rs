use async_trait::async_trait;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::team_access::caller::TeamCaller;
use serde::Serialize;

use crate::key_query_plan::filters::non_empty;
use crate::key_query_plan::sql::{RenderedQuery, SqlValue};

use super::error::{http_exception, scope_exception};
use super::query::AliasesParams;
use super::scope::AliasScope;

const TOKEN_TABLE: &str = "LiteLLM_VerificationToken";

#[derive(Debug, Clone, Serialize)]
pub struct KeyAliasesResponse {
    pub aliases: Vec<String>,
    pub total_count: i64,
    pub current_page: i64,
    pub total_pages: i64,
    pub size: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum AliasStoreError {
    #[error("the alias query failed")]
    Database(#[source] DbError),
}

// the two raw reads key_aliases makes, kept apart so a concurrent write can land between them
#[async_trait]
pub trait AliasStore: Send + Sync {
    async fn count(&self, query: &RenderedQuery) -> Result<Option<i64>, AliasStoreError>;

    async fn aliases(&self, query: &RenderedQuery) -> Result<Vec<String>, AliasStoreError>;
}

// GET /key/aliases: the route-local try body, in LiteLLM's order
pub async fn run_aliases<S>(
    store: Option<&S>,
    scope: &dyn AliasScope,
    caller: &TeamCaller,
    params: AliasesParams,
) -> Result<KeyAliasesResponse, Box<ProxyException>>
where
    S: AliasStore + ?Sized,
{
    let Some(database) = store else {
        return Err(Box::new(http_exception(
            String::from("Authentication Error, Database not connected"),
            500,
        )));
    };
    let is_proxy_admin = matches!(
        caller.user_role,
        Some(UserRole::ProxyAdmin | UserRole::ProxyAdminViewer)
    );
    let (where_sql, bound) = alias_filters(scope, is_proxy_admin, &params).await?;
    let total_count = read_count(database, &where_sql, bound.clone()).await?;
    let rows = read_page(database, &where_sql, bound, &params).await?;
    Ok(aliases_response(rows, total_count, &params))
}

// the fixed predicates, the non-admin scope and the two optional filters, each binding its own value
async fn alias_filters(
    scope: &dyn AliasScope,
    is_proxy_admin: bool,
    params: &AliasesParams,
) -> Result<(String, Vec<SqlValue>), Box<ProxyException>> {
    let mut text_params: Vec<String> = vec![String::from(UI_TEAM_ID)];
    let mut where_parts: Vec<String> = vec![
        String::from("key_alias IS NOT NULL"),
        String::from("key_alias != ''"),
        String::from("(team_id IS NULL OR team_id != $1)"),
    ];
    // a non-admin only sees the aliases of their own keys and of their teams
    if !is_proxy_admin {
        let scoped = scope
            .alias_scope(&text_params)
            .await
            .map_err(scope_exception)?;
        text_params.extend(scoped.params);
        where_parts.extend(scoped.where_parts);
    }
    if let Some(search) = non_empty(&params.search) {
        text_params.push(format!("%{search}%"));
        where_parts.push(format!("key_alias ILIKE ${}", text_params.len()));
    }
    if let Some(team_id) = non_empty(&params.team_id) {
        text_params.push(team_id.to_owned());
        where_parts.push(format!("team_id = ${}", text_params.len()));
    }
    let bound = text_params.into_iter().map(SqlValue::Text).collect();
    Ok((where_parts.join(" AND "), bound))
}

// an empty result row means zero; any other failure is the generic 500
async fn read_count<S>(
    store: &S,
    where_sql: &str,
    bound: Vec<SqlValue>,
) -> Result<i64, Box<ProxyException>>
where
    S: AliasStore + ?Sized,
{
    let sql = format!("SELECT COUNT(*) AS count FROM \"{TOKEN_TABLE}\" WHERE {where_sql}");
    match store.count(&RenderedQuery { sql, params: bound }).await {
        Ok(found) => Ok(found.unwrap_or(0)),
        Err(error) => Err(Box::new(http_exception(
            format!("Authentication Error, {error}"),
            500,
        ))),
    }
}

// the second read binds the page size and the offset after every filter value
async fn read_page<S>(
    store: &S,
    where_sql: &str,
    bound: Vec<SqlValue>,
    params: &AliasesParams,
) -> Result<Vec<String>, Box<ProxyException>>
where
    S: AliasStore + ?Sized,
{
    let skip = params
        .page
        .checked_sub(1)
        .and_then(|page| page.checked_mul(params.size))
        .unwrap_or(i64::MAX);
    let limit_index = bound.len().saturating_add(1);
    let offset_index = bound.len().saturating_add(2);
    let sql = format!(
        "SELECT key_alias FROM \"{TOKEN_TABLE}\" WHERE {where_sql} ORDER BY key_alias ASC LIMIT ${limit_index} OFFSET ${offset_index}"
    );
    let mut page_params = bound;
    page_params.push(SqlValue::BigInt(params.size));
    page_params.push(SqlValue::BigInt(skip));
    match store
        .aliases(&RenderedQuery {
            sql,
            params: page_params,
        })
        .await
    {
        Ok(found) => Ok(found),
        Err(error) => Err(Box::new(http_exception(
            format!("Authentication Error, {error}"),
            500,
        ))),
    }
}

// duplicate names stay on separate rows, and a falsey returned alias is skipped
fn aliases_response(
    rows: Vec<String>,
    total_count: i64,
    params: &AliasesParams,
) -> KeyAliasesResponse {
    let aliases = rows.into_iter().filter(|alias| !alias.is_empty()).collect();
    let total_pages = if total_count > 0 {
        total_count
            .checked_sub(1)
            .and_then(|whole| whole.checked_div(params.size))
            .and_then(|pages| pages.checked_add(1))
            .unwrap_or(i64::MAX)
    } else {
        0
    };
    KeyAliasesResponse {
        aliases,
        total_count,
        current_page: params.page,
        total_pages,
        size: params.size,
    }
}
