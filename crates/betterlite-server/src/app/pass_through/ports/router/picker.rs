use betterlite_models::decisions::Json;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::passthrough_selection::error::PassthroughSelectionError;
use betterlite_router::passthrough_selection::select::select;
use betterlite_router::passthrough_selection::selector::SelectorCaller;
use betterlite_router::passthrough_selection::types::{SelectionRequest, SelectionServices};
use betterlite_router::router_core::pipeline::resolve_catalog;
use betterlite_router::router_core::route::RouteContext;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::strategy::{self, Strategy, StrategyContext};
use betterlite_router::strategy_dispatch::selection::SelectorCall;
use betterlite_router::strategy_dispatch::selector::SelectorId;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::{Resolution, ResolutionSource, StrategyOverride};
use betterlite_server_passthrough::vertex_passthrough_auth::router_model::Deployment;
use futures_util::FutureExt as _;
use rand::rngs::StdRng;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::block_in_place;

// B396 runs simple-shuffle itself, but a routing group can name a different selector.
pub(super) struct Picker<'route> {
    pub(super) route: &'route RouteContext<'route>,
    pub(super) catalog: &'route CatalogResolver<'route>,
    pub(super) random: StdRng,
}

impl SelectorCaller for Picker<'_> {
    fn pick(
        &mut self,
        call: SelectorCall,
        selector: SelectorId,
        deployments: &[DeploymentSpec],
        _facts: &RequestFacts,
    ) -> Option<usize> {
        let strategy = match call {
            SelectorCall::LeastBusy => RoutingStrategy::LeastBusy,
            SelectorCall::UsageBasedV1 => RoutingStrategy::UsageBasedRouting,
            SelectorCall::UsageBasedV2 => RoutingStrategy::UsageBasedRoutingV2,
            SelectorCall::CostBased => RoutingStrategy::CostBasedRouting,
            SelectorCall::LatencyBased => RoutingStrategy::LatencyBasedRouting,
        };
        // B396 passes only the pool. Recover its group from the same snapshot for selector counters.
        let model_group = resolve_catalog(self.catalog, self.route.request)
            .ok()?
            .group;
        let resolution = Resolution {
            strategy,
            selector: Some(selector),
            source: ResolutionSource::RoutingGroup(model_group.clone()),
            bound: false,
            ignored_override: None,
        };
        let mut dispatch = StrategyDispatch::new(strategy, None).ok()?;
        let context = StrategyContext {
            deployments,
            model_group: &model_group,
            route: self.route,
            dispatch: &mut dispatch,
            resolution: &resolution,
        };
        let selection = strategy::select(Strategy::of(strategy)?, context, &mut self.random);
        // Only a shared least-busy read can yield. A single-thread runtime cannot block on itself.
        let runtime = Handle::try_current()
            .ok()
            .filter(|handle| matches!(handle.runtime_flavor(), RuntimeFlavor::MultiThread));
        let result = match runtime {
            Some(handle) => block_in_place(|| handle.block_on(selection)),
            None => selection.now_or_never()?,
        };
        result
            .inspect_err(|error| tracing::warn!(%error, "pass-through selection failed"))
            .ok()
    }
}

impl Picker<'_> {
    pub(super) fn deployment(
        &mut self,
        dispatch: &mut StrategyDispatch,
        services: &SelectionServices<'_, '_>,
        random: &mut StdRng,
    ) -> Result<Deployment, PassthroughSelectionError> {
        let input = self.route.request;
        let mut request = SelectionRequest {
            model: input.model,
            specific_deployment: input.specific_deployment,
            authority: input.authority,
            facts: input.facts,
            strategy: StrategyOverride::Absent,
            bindings: None,
        };
        let selected = select(dispatch, self, &mut request, services, random)?;
        Ok(Deployment {
            litellm_params: selected.deployment.litellm_params,
            model_info: Some(Json::Object(selected.deployment.model_info)),
        })
    }
}
