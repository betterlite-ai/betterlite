use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use tokio_postgres::types::ToSql;

use super::deployments::DeploymentProviders;
use super::rows::{ActivityRow, ModelActivityRow, ProviderSpendRow};
use super::sql::{
    ACTIVITY_SQL, ACTIVITY_USER_SQL, MODEL_SQL, MODEL_USER_SQL, PROVIDER_SQL, PROVIDER_USER_SQL,
};

// an internal user's own rows, or every row; the provider report's missing user is raised, not widened
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ActivityScope {
    Global,
    User(String),
}

// the two UTC midnights the query binds as $1 and $2
#[derive(Clone, Debug)]
pub struct ActivityWindow {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

#[derive(Debug, thiserror::Error)]
pub enum ActivityStoreError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("the {column} column is not a decimal: {source}")]
    Spend {
        column: &'static str,
        source: rust_decimal::Error,
    },
}

#[async_trait]
pub trait ActivityStore: Send + Sync {
    async fn activity(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ActivityRow>>, ActivityStoreError>;

    async fn model_activity(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ModelActivityRow>>, ActivityStoreError>;

    async fn provider_spend(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ProviderSpendRow>>, ActivityStoreError>;
}

// B8662 passes the shared database and the live deployment catalog; both stay optional like LiteLLM's globals
#[derive(Clone)]
pub struct ActivityState {
    pub store: Option<Arc<dyn ActivityStore>>,
    pub deployments: Option<Arc<dyn DeploymentProviders>>,
}

pub struct PostgresActivityStore {
    pub store: PostgresStore,
}

trait RowDecode: Sized {
    fn decode(row: &tokio_postgres::Row) -> Result<Self, ActivityStoreError>;
}

impl RowDecode for ActivityRow {
    fn decode(row: &tokio_postgres::Row) -> Result<Self, ActivityStoreError> {
        Ok(Self {
            date: row.try_get("date").map_err(backend)?,
            api_requests: row.try_get("api_requests").map_err(backend)?,
            total_tokens: row.try_get("total_tokens").map_err(backend)?,
        })
    }
}

impl RowDecode for ModelActivityRow {
    fn decode(row: &tokio_postgres::Row) -> Result<Self, ActivityStoreError> {
        let group = row.try_get("model_group").map_err(backend)?;
        let ActivityRow {
            date,
            api_requests,
            total_tokens,
        } = ActivityRow::decode(row)?;
        Ok(Self {
            model_group: group,
            date,
            api_requests,
            total_tokens,
        })
    }
}

impl RowDecode for ProviderSpendRow {
    fn decode(row: &tokio_postgres::Row) -> Result<Self, ActivityStoreError> {
        Ok(Self {
            model_id: row.try_get("model_id").map_err(backend)?,
            spend: spend(row)?,
        })
    }
}

async fn query<T>(
    store: &PostgresStore,
    scope: &ActivityScope,
    window: &ActivityWindow,
    global_sql: &'static str,
    user_sql: &'static str,
) -> Result<Option<Vec<T>>, ActivityStoreError>
where
    T: RowDecode,
{
    let (sql, parameters): (&'static str, Vec<&(dyn ToSql + Sync)>) = match scope {
        ActivityScope::Global => (global_sql, vec![&window.start, &window.end]),
        ActivityScope::User(user_id) => (user_sql, vec![&window.start, &window.end, user_id]),
    };
    let client = store.session().await?;
    let rows = client.query(sql, &parameters).await.map_err(backend)?;
    let mut decoded = Vec::with_capacity(rows.len());
    for row in &rows {
        decoded.push(T::decode(row)?);
    }
    Ok(Some(decoded))
}

// Postgres prints tiny double sums in exponent notation; read those with the strict scientific parser
fn parse_spend(text: &str) -> Result<Decimal, rust_decimal::Error> {
    if text.contains(['e', 'E']) {
        Decimal::from_scientific(text)
    } else {
        text.parse::<Decimal>()
    }
}

fn spend(row: &tokio_postgres::Row) -> Result<Decimal, ActivityStoreError> {
    let text: String = row.try_get("spend_text").map_err(backend)?;
    parse_spend(&text).map_err(|source| ActivityStoreError::Spend {
        column: "spend_text",
        source,
    })
}

#[async_trait]
impl ActivityStore for PostgresActivityStore {
    async fn activity(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ActivityRow>>, ActivityStoreError> {
        query(&self.store, scope, window, ACTIVITY_SQL, ACTIVITY_USER_SQL).await
    }

    async fn model_activity(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ModelActivityRow>>, ActivityStoreError> {
        query(&self.store, scope, window, MODEL_SQL, MODEL_USER_SQL).await
    }

    async fn provider_spend(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ProviderSpendRow>>, ActivityStoreError> {
        query(&self.store, scope, window, PROVIDER_SQL, PROVIDER_USER_SQL).await
    }
}
