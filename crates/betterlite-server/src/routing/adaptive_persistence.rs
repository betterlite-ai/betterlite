use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_router::adaptive_persistence::key::{SessionKey, StateKey};
use betterlite_router::adaptive_persistence::store::{
    AdaptiveStore, SessionValues, StateDelta, StateRow,
};
use thiserror::Error;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

#[cfg(test)]
mod tests;

// load_state_from_db's find_many; the order only makes the load deterministic across a replica
const FIND_STATE_SQL: &str = r#"SELECT "request_type", "model_name", "alpha", "beta"
FROM "LiteLLM_AdaptiveRouterState" WHERE "router_name" = $1
ORDER BY "request_type", "model_name""#;

// flush_state_to_db's atomic increment: the update branch adds to what another writer committed
const INCREMENT_STATE_SQL: &str = r#"INSERT INTO "LiteLLM_AdaptiveRouterState" AS state
    ("router_name", "request_type", "model_name", "alpha", "beta", "total_samples")
VALUES ($1, $2, $3, $4, $5, $6)
ON CONFLICT ("router_name", "request_type", "model_name") DO UPDATE SET
    "alpha" = state."alpha" + EXCLUDED."alpha",
    "beta" = state."beta" + EXCLUDED."beta",
    "total_samples" = state."total_samples" + EXCLUDED."total_samples",
    "last_updated_at" = CURRENT_TIMESTAMP"#;

// flush_session_to_db's upsert: the snapshot carries only the signal counters, never the transcript columns
const UPSERT_SESSION_SQL: &str = r#"INSERT INTO "LiteLLM_AdaptiveRouterSession" AS session
    ("session_id", "router_name", "model_name", "classified_type", "misalignment_count",
     "stagnation_count", "disengagement_count", "satisfaction_count", "failure_count",
     "loop_count", "exhaustion_count", "turn_count", "last_processed_turn",
     "clean_credit_awarded", "terminal_status")
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
ON CONFLICT ("session_id", "router_name", "model_name") DO UPDATE SET
    "classified_type" = EXCLUDED."classified_type",
    "misalignment_count" = EXCLUDED."misalignment_count",
    "stagnation_count" = EXCLUDED."stagnation_count",
    "disengagement_count" = EXCLUDED."disengagement_count",
    "satisfaction_count" = EXCLUDED."satisfaction_count",
    "failure_count" = EXCLUDED."failure_count",
    "loop_count" = EXCLUDED."loop_count",
    "exhaustion_count" = EXCLUDED."exhaustion_count",
    "turn_count" = EXCLUDED."turn_count",
    "last_processed_turn" = EXCLUDED."last_processed_turn",
    "clean_credit_awarded" = EXCLUDED."clean_credit_awarded",
    "terminal_status" = EXCLUDED."terminal_status",
    "last_activity_at" = CURRENT_TIMESTAMP"#;

#[derive(Debug, Error)]
pub enum AdaptiveStoreError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("the adaptive session column {column} does not fit the schema's INTEGER")]
    IntegerOverflow { column: &'static str },
}

// The two compound-key tables behind one port; the atomic increment lives in SQL for several pods
pub struct PostgresAdaptiveStore {
    pub store: Arc<PostgresStore>,
}

fn state_row(row: &Row) -> Result<StateRow, AdaptiveStoreError> {
    Ok(StateRow {
        request_type: row.try_get("request_type").map_err(backend)?,
        model_name: row.try_get("model_name").map_err(backend)?,
        alpha: row.try_get("alpha").map_err(backend)?,
        beta: row.try_get("beta").map_err(backend)?,
    })
}

fn i32_column(value: i64, column: &'static str) -> Result<i32, AdaptiveStoreError> {
    let Ok(value) = i32::try_from(value) else {
        return Err(AdaptiveStoreError::IntegerOverflow { column });
    };
    Ok(value)
}

#[async_trait]
impl AdaptiveStore for PostgresAdaptiveStore {
    type Error = AdaptiveStoreError;

    async fn find_state_rows(
        &self,
        router_name: &str,
    ) -> Result<Vec<StateRow>, AdaptiveStoreError> {
        let client = self.store.session().await?;
        let rows = client
            .query(FIND_STATE_SQL, &[&router_name])
            .await
            .map_err(backend)?;
        rows.iter().map(state_row).collect()
    }

    async fn increment_state(
        &self,
        key: &StateKey,
        delta: StateDelta,
    ) -> Result<(), AdaptiveStoreError> {
        let client = self.store.session().await?;
        let request_type = key.request_type.to_string();
        let parameters: [&(dyn ToSql + Sync); 6] = [
            &key.router_name,
            &request_type,
            &key.model_name,
            &delta.cell.alpha,
            &delta.cell.beta,
            &delta.samples,
        ];
        client
            .execute(INCREMENT_STATE_SQL, &parameters)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn upsert_session(
        &self,
        key: &SessionKey,
        values: &SessionValues,
    ) -> Result<(), AdaptiveStoreError> {
        let client = self.store.session().await?;
        let classified_type = values.classified_type.to_string();
        let misalignment = i32_column(values.misalignment_count, "misalignment_count")?;
        let stagnation = i32_column(values.stagnation_count, "stagnation_count")?;
        let disengagement = i32_column(values.disengagement_count, "disengagement_count")?;
        let satisfaction = i32_column(values.satisfaction_count, "satisfaction_count")?;
        let failure = i32_column(values.failure_count, "failure_count")?;
        let loops = i32_column(values.loop_count, "loop_count")?;
        let exhaustion = i32_column(values.exhaustion_count, "exhaustion_count")?;
        let turns = i32_column(values.turn_count, "turn_count")?;
        let last_turn = i32_column(values.last_processed_turn, "last_processed_turn")?;
        let terminal = values
            .terminal_status
            .map(|status| i32_column(status, "terminal_status"))
            .transpose()?;
        let parameters: [&(dyn ToSql + Sync); 15] = [
            &key.session_id,
            &key.router_name,
            &key.model_name,
            &classified_type,
            &misalignment,
            &stagnation,
            &disengagement,
            &satisfaction,
            &failure,
            &loops,
            &exhaustion,
            &turns,
            &last_turn,
            &values.clean_credit_awarded,
            &terminal,
        ];
        client
            .execute(UPSERT_SESSION_SQL, &parameters)
            .await
            .map_err(backend)?;
        Ok(())
    }
}
