#![cfg(test)]

use betterlite_config::sections::tag_routing::Settings;
use betterlite_router::tag_routing::service::TagPolicy;

use super::resolve;

#[test]
fn the_pinned_defaults_resolve_to_the_default_policy() {
    let policy = resolve(&Settings::default());
    assert_eq!(policy, TagPolicy::default());
}

#[test]
fn configured_values_resolve_into_the_policy() {
    let policy = resolve(&Settings {
        enable_tag_filtering: Some(true),
        tag_filtering_match_any: false,
        tag_routing_prefix: Some("group:".to_owned()),
    });
    assert_eq!(policy.enable_tag_filtering, Some(true));
    assert!(!policy.match_any);
    assert_eq!(policy.routing_prefix, "group:");
}

#[test]
fn an_unset_prefix_is_empty() {
    let policy = resolve(&Settings {
        tag_routing_prefix: None,
        ..Settings::default()
    });
    assert!(policy.routing_prefix.is_empty());
}
