use std::sync::Arc;

use super::{load_config, router_from_config, router_of};

#[test]
fn indexes_snapshots_keep_their_alias_and_group_pair() {
    let router = router_from_config(&load_config(), false);
    let catalog = router.catalog_snapshot();
    let before = router.indexes_snapshot();
    let next = router_of(
        "
model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4o}
router_settings:
  model_group_alias: {fast: chat}
  routing_groups:
    - {group_name: team, models: [chat], routing_strategy: simple-shuffle}
",
    );
    *router.indexes.write().unwrap() = next.indexes_snapshot();
    let after = router.indexes_snapshot();
    assert!(!Arc::ptr_eq(&before, &after));
    let old = router.catalog_queries(&catalog, &before);
    assert!(old.is_recognized_model("chat-alias"));
    assert!(old.is_recognized_model("cheap"));
    assert!(!old.is_recognized_model("fast"));
    assert!(!old.is_recognized_model("team"));
    let new = router.catalog_queries(&catalog, &after);
    assert!(!new.is_recognized_model("chat-alias"));
    assert!(!new.is_recognized_model("cheap"));
    assert!(new.is_recognized_model("fast"));
    assert!(new.is_recognized_model("team"));
    assert_eq!(
        router.model_group_aliases(),
        [(String::from("fast"), String::from("chat"))]
    );
}
