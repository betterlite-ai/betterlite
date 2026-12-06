use std::str::FromStr as _;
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
    ACTIVITY_SQL, ACTIVITY_USER_SQL, MODEL_ACTIVITY_SQL, MODEL_ACTIVITY_USER_SQL, PROVIDER_SQL,
    PROVIDER_USER_SQL,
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

async fn fetch_activity(
    store: &PostgresStore,
    sql: &'static str,
    parameters: &[&(dyn ToSql + Sync)],
) -> Result<Vec<ActivityRow>, ActivityStoreError> {
    let client = store.session().await?;
    let rows = client.query(sql, parameters).await.map_err(backend)?;
    let mut decoded = Vec::with_capacity(rows.len());
    for row in &rows {
        decoded.push(ActivityRow {
            date: row.try_get("date").map_err(backend)?,
            api_requests: row.try_get("api_requests").map_err(backend)?,
            total_tokens: row.try_get("total_tokens").map_err(backend)?,
        });
    }
    Ok(decoded)
}

async fn fetch_model_activity(
    store: &PostgresStore,
    sql: &'static str,
    parameters: &[&(dyn ToSql + Sync)],
) -> Result<Vec<ModelActivityRow>, ActivityStoreError> {
    let client = store.session().await?;
    let rows = client.query(sql, parameters).await.map_err(backend)?;
    let mut decoded = Vec::with_capacity(rows.len());
    for row in &rows {
        decoded.push(ModelActivityRow {
            model_group: row.try_get("model_group").map_err(backend)?,
            date: row.try_get("date").map_err(backend)?,
            api_requests: row.try_get("api_requests").map_err(backend)?,
            total_tokens: row.try_get("total_tokens").map_err(backend)?,
        });
    }
    Ok(decoded)
}

async fn fetch_provider_spend(
    store: &PostgresStore,
    sql: &'static str,
    parameters: &[&(dyn ToSql + Sync)],
) -> Result<Vec<ProviderSpendRow>, ActivityStoreError> {
    let client = store.session().await?;
    let rows = client.query(sql, parameters).await.map_err(backend)?;
    let mut decoded = Vec::with_capacity(rows.len());
    for row in &rows {
        decoded.push(ProviderSpendRow {
            model_id: row.try_get("model_id").map_err(backend)?,
            spend: spend(row)?,
        });
    }
    Ok(decoded)
}

// Postgres prints tiny double sums in exponent notation, which Decimal::from_str refuses
fn spend(row: &tokio_postgres::Row) -> Result<Decimal, ActivityStoreError> {
    let text: String = row.try_get("spend_text").map_err(backend)?;
    let parsed = if text.contains(['e', 'E']) {
        Decimal::from_scientific(&text)
    } else {
        Decimal::from_str(&text)
    };
    parsed.map_err(|source| ActivityStoreError::Spend {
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
        let rows = match scope {
            ActivityScope::Global => {
                let parameters: [&(dyn ToSql + Sync); 2] = [&window.start, &window.end];
                fetch_activity(&self.store, ACTIVITY_SQL, &parameters).await?
            }
            ActivityScope::User(user_id) => {
                let parameters: [&(dyn ToSql + Sync); 3] = [&window.start, &window.end, user_id];
                fetch_activity(&self.store, ACTIVITY_USER_SQL, &parameters).await?
            }
        };
        Ok(Some(rows))
    }

    async fn model_activity(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ModelActivityRow>>, ActivityStoreError> {
        let rows = match scope {
            ActivityScope::Global => {
                let parameters: [&(dyn ToSql + Sync); 2] = [&window.start, &window.end];
                fetch_model_activity(&self.store, MODEL_ACTIVITY_SQL, &parameters).await?
            }
            ActivityScope::User(user_id) => {
                let parameters: [&(dyn ToSql + Sync); 3] = [&window.start, &window.end, user_id];
                fetch_model_activity(&self.store, MODEL_ACTIVITY_USER_SQL, &parameters).await?
            }
        };
        Ok(Some(rows))
    }

    async fn provider_spend(
        &self,
        scope: &ActivityScope,
        window: &ActivityWindow,
    ) -> Result<Option<Vec<ProviderSpendRow>>, ActivityStoreError> {
        let rows = match scope {
            ActivityScope::Global => {
                let parameters: [&(dyn ToSql + Sync); 2] = [&window.start, &window.end];
                fetch_provider_spend(&self.store, PROVIDER_SQL, &parameters).await?
            }
            ActivityScope::User(user_id) => {
                let parameters: [&(dyn ToSql + Sync); 3] = [&window.start, &window.end, user_id];
                fetch_provider_spend(&self.store, PROVIDER_USER_SQL, &parameters).await?
            }
        };
        Ok(Some(rows))
    }
}
