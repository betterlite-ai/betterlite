use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::DateTime;
use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive as _;
use rust_decimal::prelude::ToPrimitive as _;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use crate::list_api::plan::types::FilterValue;
use crate::list_api::plan::types::Predicate;
use crate::list_api::plan::types::QueryPlan;
use crate::list_api::sql::SqlRenderError;
use crate::list_api::sql::order_by_sql;
use crate::list_api::sql::where_sql;

use super::item::BudgetListItem;

const BUDGET_TABLE: &str = "\"LiteLLM_BudgetTable\"";
const SELECTED_COLUMNS: &str = "\"budget_id\", \"max_budget\", \"soft_budget\", \"tpm_limit\", \"rpm_limit\", \"tpd_limit\", \"budget_duration\", \"budget_reset_at\", \"created_at\", \"updated_at\"";
const COUNT_SQL: &str = "SELECT COUNT(*) AS count FROM \"LiteLLM_BudgetTable\"";

#[derive(Debug, thiserror::Error)]
pub enum BudgetListError {
    #[error("could not render the budget list query")]
    Render(#[from] SqlRenderError),
    #[error("the budget list query failed")]
    Query(#[source] DbError),
    #[error("a budget value does not fit the database column type")]
    Unrepresentable,
}

#[async_trait]
pub trait BudgetListStore: Send + Sync {
    async fn count(&self, where_: &[Predicate]) -> Result<u64, BudgetListError>;
    async fn find_many(&self, plan: &QueryPlan) -> Result<Vec<BudgetListItem>, BudgetListError>;
}

pub struct PostgresBudgetListStore {
    pub store: Arc<PostgresStore>,
}

enum BudgetBind {
    Text(String),
    Int(i64),
    Money(f64),
    Timestamp(DateTime<Utc>),
}

impl BudgetBind {
    fn from_value(value: FilterValue) -> Result<Self, BudgetListError> {
        match value {
            FilterValue::Text(text) => Ok(Self::Text(text)),
            FilterValue::Int(number) => Ok(Self::Int(number)),
            FilterValue::Money(money) => money
                .to_f64()
                .map(Self::Money)
                .ok_or(BudgetListError::Unrepresentable),
            FilterValue::Timestamp(at) => Ok(Self::Timestamp(at)),
        }
    }

    fn as_sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Text(value) => value,
            Self::Int(value) => value,
            Self::Money(value) => value,
            Self::Timestamp(value) => value,
        }
    }
}

fn binds(values: Vec<FilterValue>) -> Result<Vec<BudgetBind>, BudgetListError> {
    values.into_iter().map(BudgetBind::from_value).collect()
}

fn count_statement(where_: &[Predicate]) -> Result<(String, Vec<BudgetBind>), BudgetListError> {
    let (clauses, values) = where_sql(where_, 1)?;
    let sql = if clauses.is_empty() {
        COUNT_SQL.to_owned()
    } else {
        format!("{COUNT_SQL} WHERE {clauses}")
    };
    Ok((sql, binds(values)?))
}

fn page_statement(plan: &QueryPlan) -> Result<(String, Vec<BudgetBind>), BudgetListError> {
    let (clauses, values) = where_sql(&plan.where_, 1)?;
    let mut rendered = binds(values)?;
    let limit = i64::try_from(plan.take).map_err(|_| BudgetListError::Unrepresentable)?;
    let offset = i64::try_from(plan.skip).map_err(|_| BudgetListError::Unrepresentable)?;
    let limit_index = rendered
        .len()
        .checked_add(1)
        .ok_or(SqlRenderError::PlaceholderOverflow)?;
    let offset_index = rendered
        .len()
        .checked_add(2)
        .ok_or(SqlRenderError::PlaceholderOverflow)?;
    let mut sql = format!("SELECT {SELECTED_COLUMNS} FROM {BUDGET_TABLE}");
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses);
    }
    sql.push_str(" ORDER BY ");
    sql.push_str(&order_by_sql(&plan.order));
    sql.push_str(" LIMIT $");
    sql.push_str(&limit_index.to_string());
    sql.push_str(" OFFSET $");
    sql.push_str(&offset_index.to_string());
    rendered.push(BudgetBind::Int(limit));
    rendered.push(BudgetBind::Int(offset));
    Ok((sql, rendered))
}

fn query_error(error: tokio_postgres::Error) -> BudgetListError {
    BudgetListError::Query(backend(error))
}

async fn query_rows(
    store: &PostgresStore,
    sql: &str,
    binds: &[BudgetBind],
) -> Result<Vec<Row>, BudgetListError> {
    let client = store.session().await.map_err(BudgetListError::Query)?;
    let params: Vec<&(dyn ToSql + Sync)> = binds.iter().map(BudgetBind::as_sql).collect();
    client.query(sql, &params).await.map_err(query_error)
}

#[async_trait]
impl BudgetListStore for PostgresBudgetListStore {
    async fn count(&self, where_: &[Predicate]) -> Result<u64, BudgetListError> {
        let (sql, binds) = count_statement(where_)?;
        let rows = query_rows(&self.store, &sql, &binds).await?;
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        let count: i64 = row.try_get("count").map_err(query_error)?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    async fn find_many(&self, plan: &QueryPlan) -> Result<Vec<BudgetListItem>, BudgetListError> {
        let (sql, binds) = page_statement(plan)?;
        let rows = query_rows(&self.store, &sql, &binds).await?;
        rows.iter().map(decode_row).collect()
    }
}

fn money(value: Option<f64>) -> Result<Option<Decimal>, BudgetListError> {
    value
        .map(|amount| Decimal::from_f64(amount).ok_or(BudgetListError::Unrepresentable))
        .transpose()
}

fn decode_row(row: &Row) -> Result<BudgetListItem, BudgetListError> {
    Ok(BudgetListItem {
        budget_id: row.try_get("budget_id").map_err(query_error)?,
        max_budget: money(row.try_get("max_budget").map_err(query_error)?)?,
        soft_budget: money(row.try_get("soft_budget").map_err(query_error)?)?,
        tpm_limit: row.try_get("tpm_limit").map_err(query_error)?,
        rpm_limit: row.try_get("rpm_limit").map_err(query_error)?,
        tpd_limit: row.try_get("tpd_limit").map_err(query_error)?,
        budget_duration: row.try_get("budget_duration").map_err(query_error)?,
        budget_reset_at: row.try_get("budget_reset_at").map_err(query_error)?,
        created_at: row.try_get("created_at").map_err(query_error)?,
        updated_at: row.try_get("updated_at").map_err(query_error)?,
    })
}
