use std::future::{Ready, ready};

use chrono::Utc;
use rand::Rng;

use crate::router_core::error::RoutingError;
use crate::strategy::StrategyContext;
use crate::usage_routing::select::{self as windows, WindowCounts, select_counts};

mod tests;

// The router's usage windows hold this minute's counts; a router without them enters every deployment at zero, and the estimate still counts.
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
    let deployments = context.deployments;
    let selected = match context.route.services.usage() {
        Some(stored) => {
            windows::select(stored, context.model_group, deployments, tokens, Utc::now())
        }
        None => select_counts(&WindowCounts::default(), deployments, tokens),
    };
    match selected {
        Ok(Some(index)) => ready(Ok(index)),
        // an index past the pool is how the pipeline reaches its no-deployment error
        Ok(None) => ready(Ok(deployments.len())),
        Err(error) => ready(Err(error)),
    }
}
