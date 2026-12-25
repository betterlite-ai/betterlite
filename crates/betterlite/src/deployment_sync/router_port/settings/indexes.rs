use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};

use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::routing_groups::group::RoutingGroup;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router_ports::proxy_router::indexes::RouterIndexes;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use super::{INIT_GROUPS, target_error};
use crate::deployment_sync::router_port::invalidate_router_caches;

// _init_routing_groups over the aliases the same pass published; groups that fail to index keep the old ones while the aliases apply, as the proxy logs and skips the error
pub(super) fn publish_indexes(
    router: &ProxyRouter,
    published: Option<AliasMap>,
    groups: Option<Vec<RoutingGroup>>,
) -> Result<(), RouterSettingsError> {
    if published.is_none() && groups.is_none() {
        return Ok(());
    }
    let current = router.indexes_snapshot();
    let aliases = published.unwrap_or_else(|| current.aliases.clone());
    let indexed = groups.map(|parsed| build_index(router, parsed, &aliases));
    let (routing_groups, outcome) = match indexed {
        None => (current.routing_groups.clone(), Ok(())),
        Some(Ok(index)) => (index, Ok(())),
        Some(Err(error)) => (current.routing_groups.clone(), Err(error)),
    };
    let indexes = Arc::new(RouterIndexes {
        aliases,
        routing_groups,
    });
    *router
        .indexes
        .write()
        .unwrap_or_else(PoisonError::into_inner) = indexes;
    invalidate_router_caches(router);
    outcome
}

fn build_index(
    router: &ProxyRouter,
    groups: Vec<RoutingGroup>,
    aliases: &AliasMap,
) -> Result<RoutingGroupIndex, RouterSettingsError> {
    let known: BTreeSet<String> = router
        .catalog_snapshot()
        .name_index
        .keys()
        .cloned()
        .collect();
    let targets: BTreeMap<String, String> = aliases
        .iter()
        .map(|(name, target)| {
            (
                name.clone(),
                target.resolved().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let built = RoutingGroupIndex::build(groups, &known, &targets)
        .map_err(|error| target_error(INIT_GROUPS, error.to_string()))?;
    for warning in &built.warnings {
        tracing::warn!("{warning}");
    }
    Ok(built.index)
}
