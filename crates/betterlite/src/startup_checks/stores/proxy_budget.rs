use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, PortError};
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::postgres_store::deadline::{begin_write, within_deadline};
use rust_decimal::Decimal;
use tokio_postgres::types::ToSql;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::proxy_budget::ProxyBudgetStore;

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

impl DatabaseProxyBudget {
    async fn execute_write(
        &self,
        operation: &'static str,
        sql: &'static str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<(), PortError> {
        let store = self.database.store.as_ref();
        within_deadline(operation, self.deadline_seconds, async {
            let mut client = store.session().await.map_err(PortError::from_error)?;
            let transaction = begin_write(&mut client, operation, self.deadline_seconds)
                .await
                .map_err(PortError::from_error)?;
            transaction
                .execute(sql, parameters)
                .await
                .map_err(PortError::from_error)?;
            transaction.commit().await.map_err(PortError::from_error)
        })
        .await
        .map_err(PortError::from_error)?
    }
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
            UPSERT_PROXY_BUDGET_SQL,
            &[&user_id, &amount, &budget_duration, &reset],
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
            BACKFILL_PROXY_RESET_SQL,
            &[&user_id, &reset],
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
