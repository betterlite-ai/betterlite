use super::budget_table::BudgetTable;
use async_trait::async_trait;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::{errors::DbError, session::PostgresStore};
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_server_management::bulk_team_removal::postgres::BATCH_TX_TIMEOUT;
use betterlite_server_management::team_member_budgets::{
    error::{BudgetWriteError, TeamMemberBudgetError},
    input::MemberBudgetWrite,
    ports::{MemberBudgetTransaction, MemberBudgetTransactions},
    projection::BudgetLimits,
};
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use betterlite_server_spend::member_budget_patch::{
    patch::{MemberBudgetPatchSource, member_budget_patch},
    upsert::{MembershipTarget, upsert_budget_and_membership},
};
use chrono::Utc;
use deadpool_postgres::Client;
use jiff::tz::TimeZoneDatabase;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::time::{Instant, error::Elapsed, timeout, timeout_at};
use tokio_postgres::{Row, types::ToSql};

pub(super) struct Transactions {
    pub store: Arc<PostgresStore>,
    pub reset: BudgetResetSettings,
}

pub(super) struct Transaction {
    client: Option<Client>,
    deadline: Instant,
    reset: BudgetResetSettings,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum TransactionError {
    #[error(transparent)]
    Store(#[from] DbError),
    #[error(transparent)]
    Query(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Decode(#[from] serde_json::Error),
    #[error("the member budget transaction timed out: {0}")]
    Timeout(#[from] Elapsed),
    #[error("the member budget deadline cannot be represented")]
    DeadlineOverflow,
    #[error("the member budget transaction is closed")]
    Closed,
}

impl From<TransactionError> for TeamMemberBudgetError {
    fn from(error: TransactionError) -> Self {
        Self::Budget(BudgetWriteError::Failed(Box::new(error)))
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        // A cancelled or failed transaction must never return its open SQL transaction to the pool.
        if let Some(client) = self.client.take() {
            drop(Client::take(client));
        }
    }
}

impl Transaction {
    pub(super) async fn query(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, TransactionError> {
        let client = self.client.as_ref().ok_or(TransactionError::Closed)?;
        timeout_at(self.deadline, client.query(sql, parameters))
            .await
            .map_err(TransactionError::from)?
            .map_err(TransactionError::from)
    }
}

#[async_trait]
impl MemberBudgetTransactions for Transactions {
    async fn begin(&self) -> Result<Box<dyn MemberBudgetTransaction>, TeamMemberBudgetError> {
        let client = timeout(BATCH_TX_TIMEOUT, self.store.session())
            .await
            .map_err(TransactionError::from)?
            .map_err(TransactionError::from)?;
        let transaction = Transaction {
            client: Some(client),
            deadline: Instant::now()
                .checked_add(BATCH_TX_TIMEOUT)
                .ok_or(TransactionError::DeadlineOverflow)?,
            reset: self.reset.clone(),
        };
        transaction.query("BEGIN", &[]).await?;
        Ok(Box::new(transaction))
    }
}

#[async_trait]
impl MemberBudgetTransaction for Transaction {
    async fn memberships(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamMemberBudgetError> {
        let rows = self.query(r#"SELECT (to_jsonb(m) || jsonb_build_object('litellm_budget_table', to_jsonb(b)))::text FROM "LiteLLM_TeamMembership" m LEFT JOIN "LiteLLM_BudgetTable" b ON b.budget_id=m.budget_id WHERE m.team_id=$1 AND m.user_id=ANY($2::text[])"#, &[&team_id, &user_ids]).await?;
        rows.iter()
            .map(|row| {
                let text: String = row.try_get(0).map_err(TransactionError::from)?;
                serde_json::from_str(&text)
                    .map_err(TransactionError::from)
                    .map_err(TeamMemberBudgetError::from)
            })
            .collect()
    }

    async fn shared_budget_ids(
        &self,
        budget_ids: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>, TeamMemberBudgetError> {
        let ids = budget_ids.iter().collect::<Vec<_>>();
        let rows = self.query(r#"SELECT budget_id FROM "LiteLLM_TeamMembership" WHERE budget_id=ANY($1::text[]) GROUP BY budget_id HAVING count(*)>1"#, &[&ids]).await?;
        rows.iter()
            .map(|row| {
                row.try_get(0)
                    .map_err(TransactionError::from)
                    .map_err(TeamMemberBudgetError::from)
            })
            .collect()
    }

    async fn upsert_member(&self, write: &MemberBudgetWrite) -> Result<(), TeamMemberBudgetError> {
        let text = serde_json::to_string(&write.patch).map_err(TransactionError::from)?;
        let mut provided: BTreeMap<String, JsonData> =
            serde_json::from_str(&text).map_err(TransactionError::from)?;
        provided.retain(|name, _| write.patch.supplied_fields.contains(name));
        let source = MemberBudgetPatchSource::from_provided(&provided).map_err(|error| {
            TeamMemberBudgetError::Budget(BudgetWriteError::Failed(Box::new(error)))
        })?;
        let target = MembershipTarget {
            team_id: &write.team_id,
            user_id: &write.user_id,
            existing_budget_id: write.existing_budget_id.as_deref(),
            team_default_budget_id: write.team_default_budget_id.as_deref(),
            shared_budget_ids: &write.shared_budget_ids,
        };
        let database = TimeZoneDatabase::bundled();
        let clock = BudgetResetClock {
            now: Utc::now(),
            settings: &self.reset,
            database: &database,
        };
        upsert_budget_and_membership(
            &BudgetTable(self),
            &target,
            &write.actor,
            &member_budget_patch(&source),
            &clock,
        )
        .await
        .map_err(|error| TeamMemberBudgetError::Budget(BudgetWriteError::Failed(Box::new(error))))
    }

    async fn find_budget(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetLimits>, TeamMemberBudgetError> {
        let rows = self
            .query(
                r#"SELECT row_to_json(b)::text FROM "LiteLLM_BudgetTable" b WHERE budget_id=$1"#,
                &[&budget_id],
            )
            .await?;
        rows.first()
            .map(|row| {
                let text: String = row.try_get(0).map_err(TransactionError::from)?;
                serde_json::from_str(&text)
                    .map_err(TransactionError::from)
                    .map_err(TeamMemberBudgetError::from)
            })
            .transpose()
    }

    async fn commit(&mut self) -> Result<(), TeamMemberBudgetError> {
        self.query("COMMIT", &[]).await?;
        // Only a completed COMMIT allows the pooled connection to be reused.
        drop(self.client.take());
        Ok(())
    }
}
