use std::sync::{Arc, Mutex};

use betterlite_config::sections::router_weights::Group;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::responses_affinity::history::AffinityRequest;
use betterlite_router::router_core::pipeline::Resolved;
use betterlite_router::router_core::route::{
    PromptInputs, RouteContext, RouteKind, RoutePolicy, RouteRequest,
};
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::static_eligibility::tokens::TokenLimits;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_sdk::router_completion::types::{RouterError, Selection};

use super::RoutingAdapter;
use crate::completion_ports::routing_helpers;
use crate::proxy_router::router::ProxyRouter;

// Where a pick and an eligibility probe of the same group differ.
pub(super) struct RouteShape<'route> {
    pub(super) specific_deployment: bool,
    pub(super) affinity: Option<&'route Mutex<AffinityRequest>>,
    pub(super) kind: RouteKind,
}

// What one route of a selection's group owns, so its RouteRequest can borrow it.
pub(super) struct RouteInputs<'route> {
    pub(super) model: &'route str,
    pub(super) snapshot: Arc<DeploymentCatalog>,
    pub(super) facts: RequestFacts,
    pub(super) skipped: Vec<String>,
    pub(super) scoped: Option<Group>,
    pub(super) shape: RouteShape<'route>,
}

impl RouteInputs<'_> {
    pub(super) fn request(&self) -> RouteRequest<'_> {
        RouteRequest {
            model: self.model,
            facts: &self.facts,
            authority: Authority::default(),
            environment: None,
            specific_deployment: self.shape.specific_deployment,
            affinity: self.shape.affinity,
            excluded_deployment_ids: &[],
            retry_skipped_deployment_ids: &self.skipped,
            scoped_weights: self.scoped.as_ref(),
        }
    }
}

impl RoutingAdapter {
    // the setup a pick and a health probe share: the catalog snapshot, the request facts and the pool prepare resolves
    pub(super) async fn prepared<'route>(
        &self,
        router: &ProxyRouter,
        selection: &Selection<'route>,
        shape: RouteShape<'route>,
    ) -> Result<(RouteInputs<'route>, StrategyDispatch, Resolved), RouterError> {
        let snapshot = router.catalog_snapshot();
        let facts = self.route_facts(&snapshot, selection).await;
        let inputs = RouteInputs {
            model: selection.0,
            snapshot,
            facts,
            skipped: routing_helpers::skipped_ids(selection.3),
            scoped: routing_helpers::scoped_weights(router, selection),
            shape,
        };
        let (dispatch, resolved) = self.prepare_route(router, &inputs)?;
        Ok((inputs, dispatch, resolved))
    }

    // a health probe's kind makes the health filter drop the all-unhealthy pool a route keeps as a last resort
    pub(super) fn context<'route>(
        &'route self,
        request: &'route RouteRequest<'route>,
        inputs: &'route RouteInputs<'_>,
    ) -> RouteContext<'route> {
        let limits: &(dyn TokenLimits + Sync) = self.config.limits.as_ref();
        let params: &(dyn ParamSupport + Sync) = self.config.params.as_ref();
        RouteContext {
            request,
            services: self.config.services.as_ref(),
            limits,
            params,
            policy: RoutePolicy {
                enable_pre_call_checks: self.config.enable_pre_call_checks,
                drop_params: self.config.drop_params,
                prompt: PromptInputs::default(),
                kind: inputs.shape.kind,
            },
            clients: None,
            catalog: Some(inputs.snapshot.as_ref()),
        }
    }
}
