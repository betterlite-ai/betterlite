use std::future::{Ready, ready};

use chrono::Utc;
use rand::Rng;

use crate::router_core::error::RoutingError;
use crate::strategy::StrategyContext;
use crate::usage_routing::select::{WindowCounts, select as read_windows, select_counts};

mod tests;

// get_available_deployments reads the router's minute windows; a router that keeps none enters every deployment at zero.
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
            read_windows(
                windows,
                context.model_group,
                context.deployments,
                tokens,
                Utc::now(),
            )
        },
    );
    match selected {
        Ok(Some(index)) => ready(Ok(index)),
        // an index past the pool is how the pipeline reaches its no-deployment error
        Ok(None) => ready(Ok(context.deployments.len())),
        Err(error) => ready(Err(error)),
    }
}
