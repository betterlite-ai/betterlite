use std::future::{Ready, ready};

use crate::deployment_catalog::error::CatalogLookupError;
use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::route::RouteContext;
use crate::tag_routing::deployment::TagDeployment;
use crate::tag_routing::request::RequestKwargs;
use crate::tag_routing::service::{TagRequest, TagRouter};

mod tests;

pub(super) const CONFIGURED: bool = true;

// get_deployments_for_tag through a route: the healthy pool keeps only what the request's tags, group policy and router defaults allow.
pub(super) fn apply(
    candidates: CandidateSet,
    route: &RouteContext<'_>,
) -> Ready<Result<CandidateSet, RoutingError>> {
    let kwargs = route
        .policy
        .prompt
        .request_kwargs
        .map(|object| RequestKwargs::from_object(object, route.request.model));
    let deployments = candidates.deployments;
    let tagged: Vec<TagDeployment> = deployments.iter().map(TagDeployment::from_spec).collect();
    let outcome = TagRouter::default().route(&TagRequest {
        model: route.request.model,
        group: None,
        healthy: &tagged,
        kwargs: kwargs.as_ref(),
    });
    match outcome {
        Ok(resolved) => {
            let selected = deployments
                .into_iter()
                .enumerate()
                .filter(|(index, _deployment)| resolved.selected.contains(index))
                .map(|(_index, deployment)| deployment)
                .collect();
            ready(Ok(CandidateSet {
                deployments: selected,
            }))
        }
        Err(error) => ready(Err(RoutingError::Catalog(CatalogLookupError::Reserved {
            message: error.to_string(),
        }))),
    }
}
