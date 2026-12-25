use std::sync::{Arc, PoisonError};

use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::routing_groups::index::RoutingGroupIndex;

use super::{load_config, router_from_config};
use crate::proxy_router::indexes::RouterIndexes;
use crate::proxy_router::router::ProxyRouter;

// the router's aliases plus one, with no routing groups, swapped in as the settings sync does
fn swap_in_alias(router: &ProxyRouter, alias: &str, target: &str) {
    let mut aliases = router.indexes_snapshot().aliases.clone();
    aliases.insert(alias.to_owned(), AliasTarget::Name(target.to_owned()));
    let indexes = RouterIndexes {
        aliases,
        routing_groups: RoutingGroupIndex::default(),
    };
    *router
        .indexes
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(indexes);
}

#[test]
fn indexes_a_snapshot_taken_before_a_swap_keeps_the_old_aliases_and_groups() {
    let router = router_from_config(&load_config(), false);
    let before = router.indexes_snapshot();
    swap_in_alias(&router, "late-alias", "chat");
    let after = router.indexes_snapshot();
    assert!(!before.aliases.contains_key("late-alias"));
    assert!(before.routing_groups.callable_group("cheap").is_some());
    assert!(after.aliases.contains_key("late-alias"));
    assert!(after.routing_groups.callable_group("cheap").is_none());
}

#[test]
fn indexes_catalog_queries_resolve_through_the_pair_they_borrow() {
    let router = router_from_config(&load_config(), false);
    let snapshot = router.catalog_snapshot();
    let before = router.indexes_snapshot();
    swap_in_alias(&router, "late-alias", "chat");
    let after = router.indexes_snapshot();
    let old = router.catalog_queries(&snapshot, &before);
    let new = router.catalog_queries(&snapshot, &after);
    assert!(!old.is_recognized_model("late-alias"));
    assert!(old.is_recognized_model("cheap"));
    assert!(new.is_recognized_model("late-alias"));
    assert_eq!(
        new.lookup
            .get_model_list(Some("late-alias"), None)
            .expect("the alias rows read")
            .len(),
        2
    );
}

#[test]
fn indexes_model_group_aliases_follow_the_swap() {
    let router = router_from_config(&load_config(), false);
    assert_eq!(router.model_group_aliases().len(), 2);
    swap_in_alias(&router, "late-alias", "chat");
    let aliases = router.model_group_aliases();
    assert_eq!(aliases.len(), 3);
    assert!(aliases.contains(&(String::from("late-alias"), String::from("chat"))));
}
