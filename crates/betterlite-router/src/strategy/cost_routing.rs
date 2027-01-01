use std::future::{Ready, ready};
use std::sync::Arc;
use std::time::SystemTime;

use rand::Rng;

use crate::cost_routing::costs::DeploymentCosts;
use crate::cost_routing::selection::Selection;
use crate::cost_routing::service::CostRouter;
use crate::cost_routing::window::{ColdWindows, CostWindows};
use crate::router_core::error::RoutingError;
use crate::strategy::StrategyContext;

mod tests;

// A route carries no model cost map, so this arm ranks each deployment by its own mirrored prices over the router's windows, or a cold minute without them
pub(super) fn select<R>(
    context: &StrategyContext<'_>,
    _random: &mut R,
) -> Ready<Result<usize, RoutingError>>
where
    R: Rng,
{
    let selected = context.route.services.cost().map_or_else(
        || {
            cheapest(
                &CostRouter::new(ColdWindows, Arc::new(SystemTime::now)),
                context,
            )
        },
        |router| cheapest(router, context),
    );
    ready(selected)
}

fn cheapest<W>(router: &CostRouter<W>, context: &StrategyContext<'_>) -> Result<usize, RoutingError>
where
    W: CostWindows,
{
    let costs = DeploymentCosts::from_deployments(context.deployments);
    let request = Selection {
        group: context.model_group,
        deployments: context.deployments,
        // B365 already counted the request; a request it could not count holds the pinned fallback of no tokens
        input_tokens: context
            .route
            .request
            .facts
            .input_token_count
            .map_or(0, |tokens| i64::try_from(tokens).unwrap_or(0)),
    };
    // the pinned selector answers None when no deployment is left, and the pipeline turns an index past the pool into no deployment
    router
        .select(&costs, &request)
        .map(|choice| choice.unwrap_or(context.deployments.len()))
        .map_err(|error| RoutingError::Metric {
            field: error.field(),
        })
}
