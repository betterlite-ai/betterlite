use chrono::Utc;
use rand::Rng;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::error::RoutingError;
use crate::routing_state::window_read::read_windows;
use crate::routing_state_store::RoutingStateStore;
use crate::routing_value_store::RouteValue;
use crate::strategy::StrategyContext;
use crate::usage_routing_v2::selection::{CounterKeys, Selection};
use crate::usage_v2_accounting::UsageV2Accounting;

mod tests;

// The tpm then the rpm window of each deployment, in pool order, as the router cache holds them this minute.
struct Windows {
    tpm: Vec<Option<RouteValue>>,
    rpm: Vec<Option<RouteValue>>,
}

// The router's v2 counters hold this minute's windows; a router without them counts every deployment unused and only the limits screen the pool.
pub(super) async fn select<R>(
    context: &StrategyContext<'_>,
    random: &mut R,
) -> Result<usize, RoutingError>
where
    R: Rng,
{
    let counted = match context.route.services.usage_v2() {
        // the shared read is deep enough that the router's future layout only stays in budget boxed
        Some(accounting) => Box::pin(windows(accounting, context.deployments)).await,
        None => None,
    };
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
    selection
        .choose(random)
        .map(|choice| choice.unwrap_or(context.deployments.len()))
        .map_err(|error| RoutingError::Metric {
            field: error.field(),
        })
}

// async_get_available_deployments reads the tpm and rpm keys in one batch; a key past the store's limit names a window the cache never held, so the pool reads cold.
async fn windows(
    accounting: &UsageV2Accounting<RoutingStateStore>,
    deployments: &[DeploymentSpec],
) -> Option<Windows> {
    let keys = match CounterKeys::for_deployments(deployments, Utc::now()) {
        Ok(built) => built,
        Err(error) => {
            tracing::warn!(%error, "the usage windows are unreadable, so every deployment counts unused");
            return None;
        }
    };
    let tpm_len = keys.tpm.len();
    let mut combined = keys.tpm;
    combined.extend(keys.rpm);
    let mut tpm: Vec<Option<RouteValue>> = read_windows(&accounting.counters, &combined)
        .await
        .into_iter()
        .map(|count| count.map(RouteValue::Counter))
        .collect();
    let rpm = tpm.split_off(tpm_len);
    Some(Windows { tpm, rpm })
}
