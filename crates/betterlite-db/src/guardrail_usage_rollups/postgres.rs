use chrono::NaiveDateTime;
use tokio_postgres::types::ToSql;

use crate::postgres_store::errors::{DbError, backend};
use crate::postgres_store::session::PostgresStore;

use super::{
    GuardrailCounts, GuardrailIndexRow, GuardrailRollupFailure, GuardrailRollupSink, MetricsKey,
    RollupFuture, UsageUnitIncrement, UsageUnitKey,
};

mod tests;

// create_many(skip_duplicates=True): one statement for the slice, and a request already indexed for a guardrail stays as it is
const INSERT_INDEX_SQL: &str = r#"INSERT INTO "LiteLLM_SpendLogGuardrailIndex" (request_id, guardrail_id, policy_id, start_time) SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::timestamp[]) ON CONFLICT DO NOTHING"#;

// Prisma's increment update and @updatedAt: every count adds to the stored one, and updated_at moves on insert and on update
const UPSERT_METRICS_SQL: &str = r#"INSERT INTO "LiteLLM_DailyGuardrailMetrics" (guardrail_id, date, requests_evaluated, passed_count, blocked_count, flagged_count, updated_at) VALUES ($1, $2, $3, $4, $5, $6, now()) ON CONFLICT (guardrail_id, date) DO UPDATE SET requests_evaluated = "LiteLLM_DailyGuardrailMetrics".requests_evaluated + EXCLUDED.requests_evaluated, passed_count = "LiteLLM_DailyGuardrailMetrics".passed_count + EXCLUDED.passed_count, blocked_count = "LiteLLM_DailyGuardrailMetrics".blocked_count + EXCLUDED.blocked_count, flagged_count = "LiteLLM_DailyGuardrailMetrics".flagged_count + EXCLUDED.flagged_count, updated_at = now()"#;

// cost has no COALESCE: a row written before the cost column keeps NULL, as NULL + x stays NULL in LiteLLM's increment
const UPSERT_UNITS_SQL: &str = r#"INSERT INTO "LiteLLM_DailyGuardrailUsageUnits" (guardrail_id, date, team_id, api_key, usage_unit, units, cost, untracked_units, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7::numeric::double precision, $8, now()) ON CONFLICT (guardrail_id, date, team_id, api_key, usage_unit) DO UPDATE SET units = "LiteLLM_DailyGuardrailUsageUnits".units + EXCLUDED.units, cost = "LiteLLM_DailyGuardrailUsageUnits".cost + EXCLUDED.cost, untracked_units = "LiteLLM_DailyGuardrailUsageUnits".untracked_units + EXCLUDED.untracked_units, updated_at = now()"#;

pub struct PostgresGuardrailRollups {
    pub store: PostgresStore,
}

#[derive(Debug, thiserror::Error)]
pub enum GuardrailRollupError {
    #[error("the guardrail usage write could not open a database session")]
    Connect(#[source] DbError),
    #[error("the guardrail usage statement failed")]
    Statement(#[source] DbError),
}

// DB_RETRY_SAFE_ERROR_TYPES is httpx.ConnectError alone: only a session that never opened proves nothing was sent
impl GuardrailRollupFailure for GuardrailRollupError {
    fn is_retry_safe(&self) -> bool {
        match self {
            Self::Connect(_) => true,
            Self::Statement(_) => false,
        }
    }
}

// One statement path for both daily rollups, each arm binding its own key and increments.
enum DailyUpsert<'row> {
    Metrics {
        key: &'row MetricsKey,
        counts: GuardrailCounts,
    },
    Units {
        key: &'row UsageUnitKey,
        increment: &'row UsageUnitIncrement,
    },
}

impl PostgresGuardrailRollups {
    async fn upsert(&self, row: DailyUpsert<'_>) -> Result<(), GuardrailRollupError> {
        match row {
            DailyUpsert::Metrics { key, counts } => {
                self.execute(
                    UPSERT_METRICS_SQL,
                    &[
                        &key.guardrail_id,
                        &key.date,
                        &counts.requests_evaluated,
                        &counts.passed_count,
                        &counts.blocked_count,
                        &counts.flagged_count,
                    ],
                )
                .await
            }
            DailyUpsert::Units { key, increment } => {
                self.execute(
                    UPSERT_UNITS_SQL,
                    &[
                        &key.guardrail_id,
                        &key.date,
                        &key.team_id,
                        &key.api_key,
                        &key.usage_unit,
                        &increment.units,
                        &increment.cost,
                        &increment.untracked_units,
                    ],
                )
                .await
            }
        }
    }

    async fn execute(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<(), GuardrailRollupError> {
        let client = self
            .store
            .session()
            .await
            .map_err(GuardrailRollupError::Connect)?;
        client
            .execute(statement, params)
            .await
            .map_err(|driver| GuardrailRollupError::Statement(backend(driver)))?;
        Ok(())
    }
}

impl GuardrailRollupSink for PostgresGuardrailRollups {
    type Error = GuardrailRollupError;

    fn create_index_rows<'rows>(
        &'rows self,
        rows: &'rows [GuardrailIndexRow],
    ) -> RollupFuture<'rows, Self::Error> {
        Box::pin(async move {
            let request_ids: Vec<&str> = rows.iter().map(|row| row.request_id.as_str()).collect();
            let guardrail_ids: Vec<&str> =
                rows.iter().map(|row| row.guardrail_id.as_str()).collect();
            let policy_ids: Vec<Option<&str>> =
                rows.iter().map(|row| row.policy_id.as_deref()).collect();
            let start_times: Vec<NaiveDateTime> =
                rows.iter().map(|row| row.instant.naive_utc()).collect();
            self.execute(
                INSERT_INDEX_SQL,
                &[&request_ids, &guardrail_ids, &policy_ids, &start_times],
            )
            .await
        })
    }

    fn upsert_metrics<'row>(
        &'row self,
        key: &'row MetricsKey,
        counts: GuardrailCounts,
    ) -> RollupFuture<'row, Self::Error> {
        Box::pin(self.upsert(DailyUpsert::Metrics { key, counts }))
    }

    fn upsert_units<'row>(
        &'row self,
        key: &'row UsageUnitKey,
        increment: &'row UsageUnitIncrement,
    ) -> RollupFuture<'row, Self::Error> {
        Box::pin(self.upsert(DailyUpsert::Units { key, increment }))
    }
}
