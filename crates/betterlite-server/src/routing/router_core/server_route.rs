use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::router_core::attempt::AttemptResult;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::{self, Resolved};
use betterlite_router::router_core::route::{
    ClientAccess, RouteContext, RoutePolicy, RouteRequest,
};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::static_eligibility::tokens::TokenLimits;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use rand::Rng;

use crate::routing::deployment_affinity;

// Everything one server route reads besides the catalog's answer: the request, the typed services and the settings.
#[derive(Clone, Copy)]
pub struct RouteInputs<'route> {
    pub request: &'route RouteRequest<'route>,
    pub limits: &'route (dyn TokenLimits + Sync),
    pub params: &'route (dyn ParamSupport + Sync),
    pub policy: RoutePolicy<'route>,
    pub clients: Option<ClientAccess<'route>>,
    pub catalog: Option<&'route DeploymentCatalog>,
}

// Router.async_get_available_deployment over one server route: every stage reads the config's checks through the services.
pub async fn route<R>(
    services: &dyn RouteServices,
    inputs: RouteInputs<'_>,
    dispatch: &mut StrategyDispatch,
    resolved: Resolved,
    random: &mut R,
) -> Result<AttemptResult, RoutingError>
where
    R: Rng + Send,
{
    let context = RouteContext {
        request: inputs.request,
        services,
        limits: inputs.limits,
        params: inputs.params,
        policy: inputs.policy,
        clients: inputs.clients,
        catalog: inputs.catalog,
    };
    let attempt = pipeline::route(&context, dispatch, resolved, random).await?;
    // async_pre_call_deployment_hook runs once the route selected, on the metadata the call carries
    if let Some(affinity) = services.deployment_affinity() {
        deployment_affinity::record_selection(
            affinity,
            &attempt.deployment,
            inputs.policy.prompt.request_kwargs,
        )
        .await;
    }
    Ok(attempt)
}
