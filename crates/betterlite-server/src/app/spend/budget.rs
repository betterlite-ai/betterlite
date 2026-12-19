use std::sync::Arc;

use betterlite_auth::auth_key_budgets::spend::SpendReadError;
use betterlite_auth::spend_increments::error::SpendIncrementError;
use betterlite_auth::spend_writes::error::{LayersError, SpendWriteError};
use rust_decimal::Decimal;

use crate::spend::startup::shadow::{ShadowReadFuture, ShadowSpend, ShadowWriteFuture};
use crate::state::shared::Shared;

mod tests;

// B4083's two callables over the one spend counter pair in shared.budget: get_current_spend reads it and increment_spend_counter adds to it
#[must_use]
pub fn shadow_spend(shared: &Shared) -> ShadowSpend {
    let counters = shared.budget.spend_counters();
    let reader = counters.as_ref().map(|pair| Arc::clone(&pair.reader));
    let writer = counters.map(|pair| pair.writer);
    ShadowSpend {
        read_spend: Arc::new(
            move |counter_key: String,
                  fallback_spend: Decimal,
                  max_budget: Decimal|
                  -> ShadowReadFuture {
                let source = reader.as_ref().map(Arc::clone);
                Box::pin(async move {
                    // another pod's counter may hold spend this pod never saw, so no reader refuses the read instead of answering the fallback
                    let Some(spend) = source else {
                        return Err(SpendReadError::Unverifiable { counter_key });
                    };
                    spend
                        .read_spend(&counter_key, fallback_spend, max_budget)
                        .await
                })
            },
        ),
        write_spend: Arc::new(
            move |counter_key: String, cost: Decimal| -> ShadowWriteFuture {
                let target = writer.as_ref().map(Arc::clone);
                Box::pin(async move {
                    let Some(counter) = target else {
                        let unavailable = SpendWriteError::from(LayersError::Unavailable);
                        return Err(SpendIncrementError::from(unavailable));
                    };
                    counter
                        .add_spend(&counter_key, cost)
                        .await
                        .map_err(SpendIncrementError::from)
                })
            },
        ),
    }
}
