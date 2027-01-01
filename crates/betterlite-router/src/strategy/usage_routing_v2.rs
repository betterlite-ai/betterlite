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

// the tpm and the rpm counter of every pool deployment, in pool order, as the router's counters hold them this minute
struct StoredCounts {
    tpm: Vec<Option<RouteValue>>,
    rpm: Vec<Option<RouteValue>>,
}

// get_available_deployments reads the router's minute counters; a router that keeps none counts every deployment unused.
pub(super) fn select<R>(
    context: &StrategyContext<'_>,
    random: &mut R,
) -> Ready<Result<usize, RoutingError>>
where
    R: Rng,
{
    let stored = context
        .route
        .services
        .usage_v2()
        .and_then(|accounting| stored_counts(accounting, context.deployments));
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
        tpm: stored.as_ref().map(|counts| counts.tpm.as_slice()),
        rpm: stored.as_ref().map(|counts| counts.rpm.as_slice()),
    };
    // a None answer becomes an index past the pool, which the pipeline turns into its own no-deployment error
    let selected = selection
        .choose(random)
        .map(|choice| choice.unwrap_or(context.deployments.len()));
    ready(selected.map_err(|error| RoutingError::Metric {
        field: error.field(),
    }))
}

// a counter key past the key limit cannot be stored either, so the pool reads as the cold window LiteLLM's failed read leaves
fn stored_counts(
    accounting: &UsageV2Accounting<RoutingStateStore>,
    deployments: &[DeploymentSpec],
) -> Option<StoredCounts> {
    let keys = CounterKeys::for_deployments(deployments, Utc::now())
        .inspect_err(|error| tracing::warn!(%error, "the usage counters cannot be keyed"))
        .ok()?;
    let read = |key: &RouteKey| {
        accounting
            .counters
            .read(key.as_ref())
            .map(RouteValue::Counter)
    };
    Some(StoredCounts {
        tpm: keys.tpm.iter().map(read).collect(),
        rpm: keys.rpm.iter().map(read).collect(),
    })
}
