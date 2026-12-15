use std::time::Duration;

use betterlite_db::resource_rows::model::ProxyModelTable;
use deadpool_postgres::Object as PooledClient;
use deadpool_postgres::tokio_postgres::error::SqlState;
use deadpool_postgres::tokio_postgres::{Error as PgError, Row};
use tokio::time::{Instant, timeout};

use super::PostgresTuningBaselineStore;

const MODELS: &str = r#"SELECT row_to_json(t)::text FROM "LiteLLM_ProxyModelTable" AS t"#;

async fn query(client: &mut PooledClient, deadline: Duration) -> Result<Vec<Row>, PgError> {
    let transaction = client.transaction().await?;
    // Zero disables PostgreSQL's bound. Keep it local to this transaction.
    let milliseconds = deadline
        .as_millis()
        .clamp(1, u128::from(i32::MAX.unsigned_abs()));
    let setting = format!("{milliseconds}ms");
    transaction
        .query_one(
            "SELECT set_config('statement_timeout', $1, true)",
            &[&setting],
        )
        .await?;
    let rows = transaction.query(MODELS, &[]).await?;
    transaction.commit().await?;
    Ok(rows)
}

pub(super) async fn load(store: &PostgresTuningBaselineStore) -> Option<Vec<ProxyModelTable>> {
    if store.store.pool.is_none() {
        tracing::error!("Error getting new models from DB - no database client");
        return None;
    }
    let started = Instant::now();
    let checkout = store
        .settings
        .acquire_timeout
        .min(store.settings.query_timeout);
    let mut client = match store.acquire(checkout).await {
        Ok(session) => session,
        Err(error) => {
            tracing::error!("Error getting new models from DB - {error}");
            return None;
        }
    };
    let remaining = store
        .settings
        .query_timeout
        .saturating_sub(started.elapsed());
    let rows = match timeout(remaining, query(&mut client, remaining)).await {
        Ok(Ok(found)) => found,
        Ok(Err(error)) if error.code() != Some(&SqlState::QUERY_CANCELED) => {
            tracing::error!("Error getting new models from DB - {error}");
            return None;
        }
        Ok(Err(_)) | Err(_) => {
            drop(PooledClient::take(client));
            tracing::error!("timed out reading tuning model rows");
            return None;
        }
    };
    drop(client);
    rows.iter()
        .map(|row| {
            let text: &str = row
                .try_get(0)
                .inspect_err(|error| {
                    tracing::error!("Error getting new models from DB - {error}");
                })
                .ok()?;
            serde_json::from_str(text)
                .inspect_err(|error| {
                    tracing::error!("Error getting new models from DB - {error}");
                })
                .ok()
        })
        .collect()
}
