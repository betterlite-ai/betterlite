use std::future::{Ready, ready};

use betterlite_prompts::arguments::json::{Json, Object};

use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::route::RouteContext;
use crate::routing_plugins::pipeline::{CANDIDATES_KEY, filter_by_candidates};

mod tests;

pub(super) const CONFIGURED: bool = true;

// _filter_by_routing_plugin_candidates through a route: a router without plugins, a specific deployment and an unnarrowed pool pass through
pub(super) fn apply(
    candidates: CandidateSet,
    route: &RouteContext<'_>,
) -> Ready<Result<CandidateSet, RoutingError>> {
    if route.services.routing_plugins().is_empty() || route.request.specific_deployment {
        return ready(Ok(candidates));
    }
    let Some(kept) = route
        .policy
        .prompt
        .request_kwargs
        .and_then(plugin_candidates)
    else {
        return ready(Ok(candidates));
    };
    // an empty result stays empty, so the route answers no deployment instead of the unfiltered pool
    ready(Ok(CandidateSet {
        deployments: filter_by_candidates(candidates.deployments, &kept),
    }))
}

// get_metadata_variable_name_from_kwargs, then the list the plugin pipeline stamped there
fn plugin_candidates(kwargs: &Object) -> Option<Vec<String>> {
    let channel = if kwargs.contains_key("litellm_metadata") {
        "litellm_metadata"
    } else {
        "metadata"
    };
    let Some(Json::List(names)) = kwargs.get(channel)?.as_object()?.get(CANDIDATES_KEY) else {
        return None;
    };
    Some(
        names
            .iter()
            .filter_map(Json::as_str)
            .map(str::to_owned)
            .collect(),
    )
}
