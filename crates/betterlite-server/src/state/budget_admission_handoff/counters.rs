use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_tag_budgets::rows::{BudgetRows, ModelAccessGroupBudgetRow};
use betterlite_auth::budget_counter::BudgetCounter;
use betterlite_auth::reservation_counters::cache::ReservationCounterCache;
use betterlite_auth::reservation_counters::error::ReservationCounterError;
use betterlite_auth::reservation_counters::{CounterInput, CounterServices, budget_counters};
use betterlite_auth::reservation_request::ports::ReservationCounterSource;
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_server_management::key_info::spend::OwnedDurations;
use chrono::Utc;

// B3002's counter list over the cache the central checks wrote in the same request, so member, org and project rows match
pub(crate) struct ReservationCounters {
    pub(crate) cache: Arc<dyn ReservationCounterCache>,
    pub(crate) tags: Arc<dyn BudgetRows<TagTable>>,
    pub(crate) groups: Arc<dyn BudgetRows<ModelAccessGroupBudgetRow>>,
    pub(crate) durations: OwnedDurations,
    pub(crate) database: bool,
}

#[async_trait]
impl ReservationCounterSource for ReservationCounters {
    async fn counters(
        &self,
        input: &CounterInput<'_>,
    ) -> Result<Vec<BudgetCounter>, ReservationCounterError> {
        let services = CounterServices {
            database: self.database,
            cache: self.cache.as_ref(),
            tags: self.tags.as_ref(),
            groups: self.groups.as_ref(),
            durations: &self.durations,
            now: Utc::now(),
        };
        budget_counters(input, &services).await
    }
}
