use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, PortError};
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::postgres_store::session::PostgresStore;
use deadpool_postgres::Transaction;
use rust_decimal::Decimal;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::proxy_budget::ProxyBudgetStore;
use crate::startup_checks::stores::deadline::{
    deadline_budget, statement_timeout_millis, within_deadline,
};

const UPSERT_PROXY_BUDGET_SQL: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend", "max_budget", "budget_duration", "budget_reset_at", "models")
    VALUES ($1, 0.0, $2::text::double precision, $3, $4::text::timestamp, ARRAY[]::TEXT[])
    ON CONFLICT ("user_id") DO UPDATE SET
        "max_budget" = EXCLUDED."max_budget",
        "budget_duration" = EXCLUDED."budget_duration",
        "updated_at" = CURRENT_TIMESTAMP"#;

const BACKFILL_PROXY_RESET_SQL: &str = r#"UPDATE "LiteLLM_UserTable"
    SET "budget_reset_at" = $2::text::timestamp, "spend" = 0.0, "updated_at" = CURRENT_TIMESTAMP
    WHERE "user_id" = $1 AND "budget_reset_at" IS NULL"#;

pub struct DatabaseProxyBudget {
    pub database: DatabaseHandle,
    pub reset: Arc<dyn BudgetResetCalculator>,
    pub deadline_seconds: f64,
}

enum ProxyWrite<'write> {
    Upsert {
        user_id: &'write str,
        max_budget: &'write str,
        budget_duration: &'write str,
        reset: &'write str,
    },
    BackfillReset {
        user_id: &'write str,
        reset: &'write str,
    },
}

impl DatabaseProxyBudget {
    async fn execute_write(
        &self,
        operation: &'static str,
        write: ProxyWrite<'_>,
    ) -> Result<(), PortError> {
        let limit =
            deadline_budget(operation, self.deadline_seconds).map_err(PortError::from_error)?;
        let timeout_ms = statement_timeout_millis(limit);
        let store = self.database.store.as_ref();
        within_deadline(
            operation,
            self.deadline_seconds,
            run_transaction(store, timeout_ms, write),
        )
        .await
        .map_err(PortError::from_error)?
    }
}

async fn run_transaction(
    store: &PostgresStore,
    timeout_ms: u32,
    write: ProxyWrite<'_>,
) -> Result<(), PortError> {
    let mut client = store.session().await.map_err(PortError::from_error)?;
    let transaction = client.transaction().await.map_err(PortError::from_error)?;
    let timeout = format!("{timeout_ms}ms");
    transaction
        .query_one(
            "SELECT \
                set_config('statement_timeout', CASE \
                    WHEN current_setting('statement_timeout')::interval = interval '0' \
                      OR current_setting('statement_timeout')::interval > $1::text::interval \
                    THEN $1 ELSE current_setting('statement_timeout') END, true), \
                set_config('lock_timeout', CASE \
                    WHEN current_setting('lock_timeout')::interval = interval '0' \
                      OR current_setting('lock_timeout')::interval > $1::text::interval \
                    THEN $1 ELSE current_setting('lock_timeout') END, true)",
            &[&timeout],
        )
        .await
        .map_err(PortError::from_error)?;
    execute_proxy_write(&transaction, write).await?;
    transaction.commit().await.map_err(PortError::from_error)
}

async fn execute_proxy_write(
    transaction: &Transaction<'_>,
    write: ProxyWrite<'_>,
) -> Result<(), PortError> {
    match write {
        ProxyWrite::Upsert {
            user_id,
            max_budget,
            budget_duration,
            reset,
        } => {
            transaction
                .execute(
                    UPSERT_PROXY_BUDGET_SQL,
                    &[&user_id, &max_budget, &budget_duration, &reset],
                )
                .await
                .map_err(PortError::from_error)?;
        }
        ProxyWrite::BackfillReset { user_id, reset } => {
            transaction
                .execute(BACKFILL_PROXY_RESET_SQL, &[&user_id, &reset])
                .await
                .map_err(PortError::from_error)?;
        }
    }
    Ok(())
}

#[async_trait]
impl ProxyBudgetStore for DatabaseProxyBudget {
    async fn upsert_proxy_budget(
        &self,
        user_id: &str,
        max_budget: Decimal,
        budget_duration: &str,
    ) -> Result<(), PortError> {
        let reset_at = self.reset.reset_time(budget_duration)?;
        let reset = timestamp_text(reset_at);
        let amount = max_budget.normalize().to_string();
        self.execute_write(
            "proxy budget upsert",
            ProxyWrite::Upsert {
                user_id,
                max_budget: &amount,
                budget_duration,
                reset: &reset,
            },
        )
        .await
    }

    async fn backfill_null_budget_reset(
        &self,
        user_id: &str,
        reset_at: Timestamp,
    ) -> Result<(), PortError> {
        let reset = timestamp_text(reset_at);
        self.execute_write(
            "proxy budget reset backfill",
            ProxyWrite::BackfillReset {
                user_id,
                reset: &reset,
            },
        )
        .await
    }
}

fn timestamp_text(timestamp: Timestamp) -> String {
    timestamp
        .utc()
        .naive_utc()
        .format("%Y-%m-%dT%H:%M:%S%.f")
        .to_string()
}
