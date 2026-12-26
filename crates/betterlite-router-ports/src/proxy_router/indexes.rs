use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::routing_groups::index::RoutingGroupIndex;

// The aliases and the routing groups built against them, swapped as one so a reader never pairs two generations
#[derive(Clone, Debug, Default)]
pub struct RouterIndexes {
    pub aliases: AliasMap,
    pub routing_groups: RoutingGroupIndex,
}
