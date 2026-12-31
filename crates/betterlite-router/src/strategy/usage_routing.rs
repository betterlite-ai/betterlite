use std::future::{Ready, ready};
use std::sync::PoisonError;
use std::time::Duration;

use betterlite_context::local_ttl_cache::CacheValue;
use rand::Rng;

use crate::router_core::error::RoutingError;
use crate::routing_value_store::{RouteKey, RoutingValueStore};
use crate::strategy::StrategyContext;
use crate::usage_routing::select::{WindowCounts, select as select_window, select_counts};
use crate::usage_routing::window::{Counts, UsageWindows, WindowError};

mod tests;

pub(super) fn select<R>(
    context: &StrategyContext<'_>,
    _random: &mut R,
) -> Ready<Result<usize, RoutingError>>
where
    R: Rng,
{
    let tokens = context
        .route
        .request
        .facts
        .input_token_count
        .map_or(0, |count| i64::try_from(count).unwrap_or(i64::MAX));
    let selected = context.route.services.usage().map_or_else(
        || select_counts(&WindowCounts::default(), context.deployments, tokens),
        |windows| {
            select_window(
                windows,
                context.model_group,
                context.deployments,
                tokens,
                context.route.services.usage_time(),
            )
        },
    );
    ready(selected.map(|index| index.unwrap_or(context.deployments.len())))
}

// The local cache sorts object keys. Keep the serialized map as text so a tie follows insertion order.
impl UsageWindows for RoutingValueStore {
    fn read(&self, key: &str) -> Result<Option<Counts>, WindowError> {
        let parsed = RouteKey::parse(key).map_err(|_error| WindowError::Unavailable)?;
        let stored = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(parsed.as_ref())
            .map_err(|_error| WindowError::Unavailable)?;
        match stored {
            Some(CacheValue::Text(text)) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|_error| WindowError::Unavailable),
            None => Ok(None),
            Some(_) => Err(WindowError::Unavailable),
        }
    }

    fn write(&self, key: &str, counts: &Counts, ttl_seconds: i64) -> Result<(), WindowError> {
        let parsed = RouteKey::parse(key).map_err(|_error| WindowError::Unavailable)?;
        let encoded = serde_json::to_string(counts)
            .and_then(|text| serde_json::to_string(&text))
            .map_err(|_error| WindowError::Unavailable)?;
        let ttl = Duration::from_secs(u64::try_from(ttl_seconds).unwrap_or_default()).as_secs_f64();
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set(parsed.as_ref(), CacheValue::Text(encoded), Some(ttl))
            .map_err(|_error| WindowError::Unavailable)
    }
}
