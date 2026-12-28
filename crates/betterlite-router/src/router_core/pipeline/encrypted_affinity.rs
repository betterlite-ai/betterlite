use std::sync::PoisonError;

use crate::model_catalog_lookup::alias::AliasMap;
use crate::model_catalog_lookup::lookup::CatalogLookup;
use crate::responses_affinity::filter::AffinityCheck;
use crate::responses_affinity::history::FilterRequest;
use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::route::RouteContext;
use crate::routing_groups::index::RoutingGroupIndex;

// EncryptedContentAffinityCheck.async_filter_deployments, synchronous so the request lock never spans an await
pub(super) fn encrypted_affinity(
    context: &RouteContext<'_>,
    group: &str,
    set: CandidateSet,
) -> Result<CandidateSet, RoutingError> {
    let (Some(settings), Some(parts)) = (
        context.services.responses_affinity(),
        context.request.affinity,
    ) else {
        return Ok(set);
    };
    // the check calls only Router.get_deployment, which reads the id map alone
    let aliases = AliasMap::new();
    let groups = RoutingGroupIndex::default();
    let no_provider = |_: &str| None::<String>;
    let lookup = context.catalog.map(|catalog| CatalogLookup {
        catalog,
        model_group_alias: &aliases,
        routing_groups: &groups,
        inferred_provider: &no_provider,
    });
    let credentials = context.services.credential_list();
    let check = AffinityCheck::new(settings.clone(), lookup.as_ref(), &credentials);
    let deployments = check.filter(FilterRequest {
        model: group,
        deployments: &set.deployments,
        history: parts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .history(),
    })?;
    Ok(CandidateSet { deployments })
}
