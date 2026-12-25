use std::future::{Ready, ready};

use chrono::Utc;
use rand::Rng;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::error::RoutingError;
use crate::router_observations::counter::CounterSink as _;
use crate::routing_state_store::RoutingStateStore;
use crate::routing_value_store::{RouteKey, RouteValue};
use crate::strategy::StrategyContext;
use crate::usage_routing_v2::selection::{CounterKeys, Selection};
use crate::usage_v2_accounting::UsageV2Accounting;

mod tests;

// The tpm then the rpm window of each deployment, in pool order, as the router's v2 counters hold them this minute.
struct Windows {
    tpm: Vec<Option<RouteValue>>,
    rpm: Vec<Option<RouteValue>>,
}

// The router's v2 counters hold this minute's windows; a router without them counts every deployment unused and only the limits screen the pool.
pub(super) fn select<R>(
    context: &StrategyContext<'_>,
    random: &mut R,
) -> Ready<Result<usize, RoutingError>>
where
    R: Rng,
{
    let counted = context
        .route
        .services
        .usage_v2()
        .and_then(|accounting| windows(accounting, context.deployments));
    let selection = Selection {
        group: context.route.request.model,
        deployments: context.deployments,
        // B365 already counted the request; a request it could not count falls back to no tokens
        input_tokens: context
            .route
            .request
            .facts
            .input_token_count
            .map_or(0, |tokens| i64::try_from(tokens).unwrap_or(0)),
        tpm: counted.as_ref().map(|read| read.tpm.as_slice()),
        rpm: counted.as_ref().map(|read| read.rpm.as_slice()),
    };
    // a None answer becomes an index past the pool, which the pipeline turns into its own no-deployment error
    let selected = selection
        .choose(random)
        .map(|choice| choice.unwrap_or(context.deployments.len()));
    ready(selected.map_err(|error| RoutingError::Metric {
        field: error.field(),
    }))
}

// A key past the store's limit names a window the cache never held, so the pool reads cold.
fn windows(
    accounting: &UsageV2Accounting<RoutingStateStore>,
    deployments: &[DeploymentSpec],
) -> Option<Windows> {
    let keys = match CounterKeys::for_deployments(deployments, Utc::now()) {
        Ok(keys) => keys,
        Err(error) => {
            tracing::warn!(%error, "the usage windows are unreadable, so every deployment counts unused");
            return None;
        }
    };
    let read = |listed: &[RouteKey]| -> Vec<Option<RouteValue>> {
        listed
            .iter()
            .map(|key| {
                accounting
                    .counters
                    .read(key.as_ref())
                    .map(RouteValue::Counter)
            })
            .collect()
    };
    Some(Windows {
        tpm: read(keys.tpm.as_slice()),
        rpm: read(keys.rpm.as_slice()),
    })
}
