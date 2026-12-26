use std::sync::{Arc, Mutex};

use betterlite_config::sections::router_weights::Group;
use betterlite_prompts::arguments::json::Object;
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
use betterlite_router::tag_routing::service::TagPolicy;
use betterlite_router::weighted_failover::EXCLUDED_DEPLOYMENT_IDS;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{RouterError, Selection};

use super::RoutingAdapter;
use crate::completion_ports::errors::RETRY_SKIPPED;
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
    pub(super) excluded: Vec<String>,
    // the request kwargs async_get_available_deployment hands the tag, affinity and budget stages
    pub(super) kwargs: Object,
    pub(super) scoped: Option<Group>,
    pub(super) shape: RouteShape<'route>,
    // the startup tag policy under the enable_tag_filtering and tag_routing_prefix update_settings applied, read again for every route
    pub(super) tags: TagPolicy,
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
    let facts = adapter.route_facts(&snapshot, selection).await;
    let kwargs = request_kwargs(selection.3)?;
    let inputs = RouteInputs {
        model: selection.0,
        snapshot,
        facts,
        skipped: routing_helpers::listed_ids(selection.3, RETRY_SKIPPED),
        excluded: routing_helpers::listed_ids(selection.3, EXCLUDED_DEPLOYMENT_IDS),
        kwargs,
        scoped: routing_helpers::scoped_weights(router, selection),
        shape,
        tags: router.applied_settings().tag_policy(&adapter.config.tags),
    };
    let (dispatch, resolved) = adapter.prepare_route(router, &inputs)?;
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
            enable_pre_call_checks: adapter.config.enable_pre_call_checks,
            drop_params: adapter.config.drop_params,
            prompt: PromptInputs {
                messages: None,
                request_kwargs: Some(&inputs.kwargs),
            },
            kind: inputs.shape.kind,
            tags: Some(&inputs.tags),
        },
        clients: None,
        catalog: Some(inputs.snapshot.as_ref()),
    }
}

// the request map in the prompt crate's JSON type, which the route stages read their kwargs in
fn request_kwargs(request: &RequestMap) -> Result<Object, RouterError> {
    serde_json::to_value(request)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            RouterError::from(format!(
                "the request could not be read as routing kwargs: {error}"
            ))
        })
}
