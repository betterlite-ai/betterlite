use std::collections::BTreeMap;

use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::routing_groups::index::RoutingGroupIndex;

#[derive(Clone, Debug)]
pub struct RouterIndexes {
    pub aliases: AliasMap,
    pub routing_groups: RoutingGroupIndex,
}

impl RouterIndexes {
    // Even an alias left empty by an unset environment variable shadows a group of the same name.
    #[must_use]
    pub fn alias_targets(&self) -> BTreeMap<String, String> {
        self.aliases
            .iter()
            .map(|(name, target)| {
                (
                    name.clone(),
                    target.resolved().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }
}
