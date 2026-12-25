pub mod cost_routing;
pub mod lar1_routing;
pub mod latency_routing;
pub mod least_busy;
pub mod usage_routing;
pub mod usage_routing_v2;

use rand::Rng;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::candidates::weights;
use crate::router_core::error::RoutingError;
use crate::router_core::route::RouteContext;
use crate::simple_shuffle::{pick, scoped};
use crate::strategy_dispatch::service::StrategyDispatch;
use crate::strategy_dispatch::strategy::RoutingStrategy;
use crate::strategy_dispatch::types::Resolution;

// The selection algorithm a configured routing strategy runs, once B395 has resolved which one applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    SimpleShuffle,
    LeastBusy,
    LatencyBasedRouting,
    CostBasedRouting,
    UsageBasedRouting,
    UsageBasedRoutingV2,
    Lar1,
}

impl Strategy {
    // provider-budget-routing selects no deployment of its own, so LiteLLM falls through to the no-deployment error
    #[must_use]
    pub const fn of(routing: RoutingStrategy) -> Option<Self> {
        match routing {
            RoutingStrategy::SimpleShuffle => Some(Self::SimpleShuffle),
            RoutingStrategy::LeastBusy => Some(Self::LeastBusy),
            RoutingStrategy::LatencyBasedRouting => Some(Self::LatencyBasedRouting),
            RoutingStrategy::CostBasedRouting => Some(Self::CostBasedRouting),
            RoutingStrategy::UsageBasedRouting => Some(Self::UsageBasedRouting),
            RoutingStrategy::UsageBasedRoutingV2 => Some(Self::UsageBasedRoutingV2),
            RoutingStrategy::Lar1 => Some(Self::Lar1),
            RoutingStrategy::ProviderBudgetRouting => None,
        }
    }
}

// What one strategy weighs the pool by, besides the randomness the caller injects.
pub struct StrategyContext<'context> {
    pub deployments: &'context [DeploymentSpec],
    // the model group the request resolved to, which the counter keys name
    pub model_group: &'context str,
    pub route: &'context RouteContext<'context>,
    pub dispatch: &'context mut StrategyDispatch,
    pub resolution: &'context Resolution,
}

// The one selection call a route makes: each arm calls only the code that owns that strategy.
pub async fn select<R>(
    strategy: Strategy,
    context: StrategyContext<'_>,
    random: &mut R,
) -> Result<usize, RoutingError>
where
    R: Rng + Send,
{
    match strategy {
        Strategy::SimpleShuffle => shuffle(&context, random),
        Strategy::LeastBusy => least_busy::select(&context, random).await,
        Strategy::LatencyBasedRouting => latency_routing::select(&context, random).await,
        Strategy::CostBasedRouting => cost_routing::select(&context, random).await,
        Strategy::UsageBasedRouting => usage_routing::select(&context, random).await,
        Strategy::UsageBasedRoutingV2 => usage_routing_v2::select(&context, random).await,
        Strategy::Lar1 => lar1_routing::select(&context, random).await,
    }
}

// simple_shuffle: the request's scoped weights for the group decide first, then weight, rpm and tpm
fn shuffle<R>(context: &StrategyContext<'_>, random: &mut R) -> Result<usize, RoutingError>
where
    R: Rng,
{
    let candidates = weights(context.deployments)?;
    let Some(group) = context.route.request.scoped_weights else {
        return Ok(pick(&candidates, random)?);
    };
    // a deployment without an id weighs 0, and no validated weight is keyed by an empty id
    let ids = context
        .deployments
        .iter()
        .map(|deployment| deployment.id().unwrap_or_default());
    let eligible: Vec<_> = ids.zip(candidates).collect();
    Ok(scoped::select(&eligible, group, random)?)
}

mod tests;
