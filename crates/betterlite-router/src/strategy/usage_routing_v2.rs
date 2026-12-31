use std::future::{Ready, ready};

use rand::Rng;

use crate::router_core::error::RoutingError;
use crate::router_core::services::UsageV2;
use crate::router_observations::counter::CounterSink as _;
use crate::routing_value_store::{RouteKey, RouteValue};
use crate::strategy::StrategyContext;
use crate::usage_routing_v2::selection::{CounterKeys, Selection};

mod tests;

pub(super) fn select<R>(
    context: &StrategyContext<'_>,
    random: &mut R,
) -> Ready<Result<usize, RoutingError>>
where
    R: Rng,
{
    let counts = context.route.services.usage_v2().and_then(|service| {
        let keys =
            CounterKeys::for_deployments(context.deployments, context.route.services.usage_time())
                .inspect_err(|error| tracing::warn!(%error, "the usage window keys are unreadable"))
                .ok()?;
        Some((read(service, &keys.tpm), read(service, &keys.rpm)))
    });
    let selection = Selection {
        group: context.model_group,
        deployments: context.deployments,
        // B365 already counted the request; a request it could not count falls back to no tokens
        input_tokens: context
            .route
            .request
            .facts
            .input_token_count
            .map_or(0, |tokens| i64::try_from(tokens).unwrap_or(0)),
        tpm: counts.as_ref().map(|(tokens, _)| tokens.as_slice()),
        rpm: counts.as_ref().map(|(_, requests)| requests.as_slice()),
    };
    // a None answer becomes an index past the pool, which the pipeline turns into its own no-deployment error
    let selected = selection
        .choose(random)
        .map(|choice| choice.unwrap_or(context.deployments.len()));
    ready(selected.map_err(|error| RoutingError::Metric {
        field: error.field(),
    }))
}

// CounterSink reads both synchronous integer increments and the async accounting service's decimal increments.
fn read(service: &UsageV2, keys: &[RouteKey]) -> Vec<Option<RouteValue>> {
    keys.iter()
        .map(|key| service.counters.read(key.as_ref()).map(RouteValue::Counter))
        .collect()
}
