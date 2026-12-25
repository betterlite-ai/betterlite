use betterlite_auth::auth_invalidation::ports::SpendCounterCache;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_invalidation::{SPEND_COUNTER_TTL_SECONDS, SPEND_DB_FLOOR_TTL_SECONDS};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use tracing::warn;

use crate::key_spend_reset::error::{CounterError, KeySpendResetError};

// _set_spend_counter_with_floor_and_broadcast: the counter and its floor marker are set, never deleted, and broadcast after both memories hold them.
pub async fn set_spend_counter(
    spend: &dyn SpendCounterCache,
    transport: &dyn InvalidationTransport,
    counter_key: &str,
    value: Decimal,
) -> Result<(), KeySpendResetError> {
    let amount = value
        .to_f64()
        .ok_or(KeySpendResetError::SpendOutOfRange(value))?;
    spend
        .set_memory(counter_key, amount, SPEND_COUNTER_TTL_SECONDS)
        .map_err(CounterError::from)?;
    if let Err(error) = spend
        .set_redis(counter_key, amount, SPEND_COUNTER_TTL_SECONDS)
        .await
    {
        warn!(
            subject = counter_key,
            error = %error,
            "Failed to update spend counter {counter_key} in Redis: {error}. Budget checks may use stale value until counter expires."
        );
    }
    let floor_key = format!("spend_db_floor:{counter_key}");
    spend
        .set_memory(&floor_key, amount, SPEND_DB_FLOOR_TTL_SECONDS)
        .map_err(CounterError::from)?;
    transport
        .publish(counter_key, Some(amount), Some(SPEND_COUNTER_TTL_SECONDS))
        .await;
    transport
        .publish(&floor_key, Some(amount), Some(SPEND_DB_FLOOR_TTL_SECONDS))
        .await;
    Ok(())
}
