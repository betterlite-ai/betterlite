use async_trait::async_trait;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReadFailure, SpendReader};
use betterlite_auth::current_spend::{CurrentSpend, CurrentSpendError, SpendQuery};
use betterlite_auth::spend_reads::batch::NoSpendBatch;
use betterlite_auth::spend_reseed::reseed::CoalescedError;
use betterlite_auth::spend_reseed::rows::SpendCounterRows;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_db::spend_rows::rows::SpendCounterRows as DbSpendCounterRows;
use rust_decimal::Decimal;

use crate::budget_services::BudgetServices;
use crate::budget_services::reservation::SpendCounterEngine;

// Validation runs before the reservation batch and still checks spend when reservations are disabled.
pub(crate) struct ValidationSpend<'budget> {
    pub(crate) budget: &'budget BudgetServices,
    pub(crate) fail_closed: bool,
}

#[async_trait]
impl SpendReader for ValidationSpend<'_> {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        let Some(counters) = &self.budget.settled.validation else {
            return Err(SpendReadError::Unverifiable {
                counter_key: query.counter_key.to_owned(),
            });
        };
        counters.current_spend(query, self.fail_closed).await
    }
}

// The shadow job reader always permits unverified fallback spend. A virtual key needs the proxy's policy.
#[async_trait]
pub(in crate::budget_services) trait ValidationCounters:
    Send + Sync
{
    async fn current_spend(
        &self,
        query: &SpendQuery<'_>,
        fail_closed: bool,
    ) -> Result<Decimal, SpendReadError>;
}

#[async_trait]
impl<Memory, Rows> ValidationCounters for SpendCounterEngine<Memory, Rows>
where
    Memory: MemoryCacheOps + 'static,
    Rows: SpendCounterRows + DbSpendCounterRows + 'static,
{
    async fn current_spend(
        &self,
        query: &SpendQuery<'_>,
        fail_closed: bool,
    ) -> Result<Decimal, SpendReadError> {
        let spend = CurrentSpend {
            cache: self.writes.layers.as_ref(),
            batch: &NoSpendBatch,
            reseed: self.writes.reseed.as_ref(),
            fail_closed_budget_enforcement: fail_closed,
        };
        spend
            .get_current_spend(query)
            .await
            .map_err(|error| match error {
                CurrentSpendError::Unverifiable { counter_key } => {
                    SpendReadError::Unverifiable { counter_key }
                }
                CurrentSpendError::Cache(source)
                | CurrentSpendError::Reseed(CoalescedError::Cache(source)) => {
                    SpendReadError::Cache(SpendReadFailure {
                        message: source.to_string(),
                    })
                }
                CurrentSpendError::Value(source)
                | CurrentSpendError::Reseed(CoalescedError::Spend(source)) => {
                    SpendReadError::Value(source)
                }
                CurrentSpendError::Batch(source)
                | CurrentSpendError::Reseed(CoalescedError::Batch(source)) => {
                    SpendReadError::Batch(source)
                }
            })
    }
}
