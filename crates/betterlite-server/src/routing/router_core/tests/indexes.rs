use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router_ports::proxy_router::indexes::RouterIndexes;

use super::{COOLDOWN_CONFIG, cooldown_runtime, routed_over};

// the settings sync swaps an alias into the running router, and the next route of that name lands on its target group
#[tokio::test]
async fn indexes_route_an_alias_added_at_runtime_to_its_target_group() {
    let (_runtime, handle, services) = cooldown_runtime(COOLDOWN_CONFIG, true);
    let router = handle.get().unwrap();
    let startup: BTreeMap<String, String> = router.model_group_aliases().into_iter().collect();
    routed_over(&services, "fast", &router.catalog_snapshot(), &startup)
        .await
        .unwrap_err();
    let current = router.indexes_snapshot();
    let mut aliases = current.aliases.clone();
    aliases.insert(String::from("fast"), AliasTarget::Name(String::from("g")));
    let swapped = RouterIndexes {
        aliases,
        routing_groups: current.routing_groups.clone(),
    };
    *router.indexes.write().unwrap() = Arc::new(swapped);
    let live: BTreeMap<String, String> = router.model_group_aliases().into_iter().collect();
    let chosen = routed_over(&services, "fast", &router.catalog_snapshot(), &live)
        .await
        .unwrap();
    assert_eq!(chosen.model_name, "g");
}
