use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::router_runtime_settings::RouterRuntimeSettings;

use crate::deployment_sync::ports::DeploymentRouter as _;

use super::{build, deployment, router, target_error, update};

const CHEAP_GROUP: &str =
    r#"[{"group_name": "cheap", "models": ["chat"], "routing_strategy": "simple-shuffle"}]"#;

#[test]
fn indexes_a_row_swaps_its_routing_groups_and_aliases_into_the_live_router() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")]));
    let mut runtime = RouterRuntimeSettings::default();
    update(
        &port,
        &mut runtime,
        &[
            ("model_group_alias", r#"{"fast": "chat"}"#),
            ("routing_groups", CHEAP_GROUP),
        ],
    )
    .unwrap();
    let live = handle.get().unwrap();
    let indexes = live.indexes_snapshot();
    assert_eq!(
        indexes.aliases.get("fast").and_then(AliasTarget::resolved),
        Some("chat")
    );
    assert!(indexes.routing_groups.callable_group("cheap").is_some());
    let snapshot = live.catalog_snapshot();
    assert!(
        live.catalog_queries(&snapshot, &indexes)
            .is_recognized_model("fast")
    );
}

// the alias the same row adds shadows the priority group, so the groups fail to index while the alias applies
#[test]
fn indexes_groups_validate_against_the_aliases_their_row_publishes() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")]));
    let mut runtime = RouterRuntimeSettings::default();
    let (name, message) = target_error(update(
        &port,
        &mut runtime,
        &[
            ("model_group_alias", r#"{"urgent": "chat"}"#),
            (
                "routing_groups",
                r#"[{"group_name": "urgent", "models": ["chat"], "routing_strategy": "priority", "model_priorities": {"chat": 1}}]"#,
            ),
        ],
    ));
    assert_eq!(name, "init_routing_groups");
    assert!(
        message.contains("Priority routing group names must not shadow"),
        "{message}"
    );
    let indexes = handle.get().unwrap().indexes_snapshot();
    assert!(indexes.aliases.contains_key("urgent"));
    assert!(indexes.routing_groups.callable_group("urgent").is_none());
}

#[test]
fn indexes_an_invalid_routing_groups_row_keeps_the_old_index() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")]));
    let mut runtime = RouterRuntimeSettings::default();
    update(&port, &mut runtime, &[("routing_groups", CHEAP_GROUP)]).unwrap();
    let (name, _message) = target_error(update(&port, &mut runtime, &[("routing_groups", "[1]")]));
    assert_eq!(name, "init_routing_groups");
    let indexes = handle.get().unwrap().indexes_snapshot();
    assert!(indexes.routing_groups.callable_group("cheap").is_some());
}
