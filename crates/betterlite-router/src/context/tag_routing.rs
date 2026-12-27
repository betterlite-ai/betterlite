use std::collections::BTreeMap;
use std::future::{Ready, ready};

use crate::model_catalog_lookup::listing::get_all_deployments;
use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::route::{RouteContext, RouteKind};
use crate::router_predicates::JsonMap;
use crate::router_runtime_settings::applied::AppliedSettings;
use crate::tag_routing::deployment::TagDeployment;
use crate::tag_routing::request::RequestKwargs;
use crate::tag_routing::service::{TagPolicy, TagRequest, TagRouter};

mod tests;

pub(super) const CONFIGURED: bool = true;

// Keep the policy and the request it filters together across the asynchronous selection stages.
#[derive(Debug, PartialEq, Eq)]
pub struct TagInputs {
    model: String,
    router: TagRouter,
    kwargs: RequestKwargs,
}

impl TagInputs {
    pub fn from_request(
        model: String,
        request: &JsonMap,
        startup: Option<&TagPolicy>,
        applied: &AppliedSettings,
    ) -> Result<Self, serde_json::Error> {
        let mut policy = startup.cloned().unwrap_or_default();
        policy.enable_tag_filtering = applied.enable_tag_filtering.or(policy.enable_tag_filtering);
        if let Some(prefix) = &applied.tag_routing_prefix {
            policy.routing_prefix.clone_from(prefix);
        }
        // Only the two metadata buckets and the request override cross into the prompt argument type.
        let fields: BTreeMap<_, _> = request
            .iter()
            .filter(|(key, _)| {
                matches!(
                    key.as_str(),
                    "metadata" | "litellm_metadata" | "enable_tag_filtering"
                )
            })
            .collect();
        let kwargs = if fields.is_empty() {
            RequestKwargs::default()
        } else {
            let object = serde_json::from_value(serde_json::to_value(fields)?)?;
            RequestKwargs::from_object(&object, &model)
        };
        Ok(Self {
            model,
            router: TagRouter { policy },
            kwargs,
        })
    }
}

// get_deployments_for_tag through a route: the healthy pool keeps only what the request's tags, group policy and router defaults allow.
pub(super) fn apply(
    candidates: CandidateSet,
    route: &RouteContext<'_>,
) -> Ready<Result<CandidateSet, RoutingError>> {
    if route.policy.kind == RouteKind::Blocking {
        return ready(Ok(candidates));
    }
    let kwargs = route
        .policy
        .prompt
        .request_kwargs
        .map(|object| RequestKwargs::from_object(object, route.request.model));
    let startup;
    let (model, router, arguments) = match route.policy.tags {
        Some(tags) => (tags.model.as_str(), &tags.router, Some(&tags.kwargs)),
        None => {
            startup = TagRouter {
                policy: route.services.tag_policy().cloned().unwrap_or_default(),
            };
            (route.request.model, &startup, kwargs.as_ref())
        }
    };
    let deployments = candidates.deployments;
    let tagged: Vec<TagDeployment> = deployments.iter().map(TagDeployment::from_spec).collect();
    // Overrides and known tags come from the name index, even when selection expanded a routing group.
    let group = route.catalog.map(|catalog| {
        get_all_deployments(catalog, model, None, None)
            .iter()
            .map(TagDeployment::from_spec)
            .collect::<Vec<_>>()
    });
    let request = TagRequest {
        model,
        group: group.as_deref(),
        healthy: &tagged,
        kwargs: arguments,
    };
    let outcome = match router.route(&request) {
        Ok(resolved) => resolved,
        Err(error) => return ready(Err(RoutingError::TagRouting(error))),
    };
    let selected = deployments
        .into_iter()
        .enumerate()
        .filter(|(index, _deployment)| outcome.selected.contains(index))
        .map(|(_index, deployment)| deployment)
        .collect();
    ready(Ok(CandidateSet {
        deployments: selected,
    }))
}
