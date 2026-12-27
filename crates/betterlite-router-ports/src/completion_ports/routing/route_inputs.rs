use std::sync::{Arc, Mutex};

use betterlite_config::sections::router_weights::Group;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::context::tag_routing::TagInputs;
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
use crate::completion_ports::errors::{EXCLUDED_IDS, RETRY_SKIPPED};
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
    pub(super) tags: Option<TagInputs>,
    pub(super) excluded: Vec<String>,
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
            excluded_deployment_ids: &self.excluded,
            retry_skipped_deployment_ids: &self.skipped,
            scoped_weights: self.scoped.as_ref(),
        }
    }
}

// the setup a pick and a health probe share: the catalog snapshot, the request facts and the pool prepare resolves
pub(super) async fn prepared_route<'route>(
    adapter: &RoutingAdapter,
    router: &ProxyRouter,
    selection: &Selection<'route>,
    shape: RouteShape<'route>,
) -> Result<(RouteInputs<'route>, StrategyDispatch, Resolved), RouterError> {
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let tags = match shape.kind {
        RouteKind::Blocking => None,
        RouteKind::Selection | RouteKind::HealthProbe => Some(TagInputs::from_request(
            selection.0,
            selection.3,
            adapter.config.services.tag_policy(),
            &router.applied_settings(),
        )?),
    };
    let facts = adapter.route_facts(&snapshot, selection).await;
    let mut inputs = RouteInputs {
        model: selection.0,
        snapshot,
        facts,
        tags,
        excluded: routing_helpers::skipped_ids(selection.3, EXCLUDED_IDS),
        skipped: routing_helpers::skipped_ids(selection.3, RETRY_SKIPPED),
        scoped: routing_helpers::scoped_weights(&indexes, selection),
        shape,
    };
    let (dispatch, resolved) = adapter.prepare_route(router, &mut inputs, &indexes)?;
    Ok((inputs, dispatch, resolved))
}

// a health probe's kind makes the health filter drop the all-unhealthy pool a route keeps as a last resort
pub(super) fn route_context<'route>(
    adapter: &'route RoutingAdapter,
    request: &'route RouteRequest<'route>,
    inputs: &'route RouteInputs<'_>,
) -> RouteContext<'route> {
    let limits: &(dyn TokenLimits + Sync) = adapter.config.limits.as_ref();
    let params: &(dyn ParamSupport + Sync) = adapter.config.params.as_ref();
    RouteContext {
        request,
        services: adapter.config.services.as_ref(),
        limits,
        params,
        policy: RoutePolicy {
            tags: inputs.tags.as_ref(),
            enable_pre_call_checks: adapter.config.enable_pre_call_checks,
            drop_params: adapter.config.drop_params,
            prompt: PromptInputs::default(),
            kind: inputs.shape.kind,
        },
        clients: None,
        catalog: Some(inputs.snapshot.as_ref()),
    }
}
