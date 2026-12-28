use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_patterns::decision::{ModelAccessContext, can_object_call_model};
use betterlite_auth::auth_model_patterns::grant::ModelGrantPattern;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_error::proxy_error_types::ModelAccessObject;
use betterlite_models::decisions::Json;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::routing_groups::group::RoutingGroup;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::strategy_dispatch::groups::GroupStrategy;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use tokio_util::task::TaskTracker;

use super::{CheckCollaborators, install_router_cell, router_config, state_for};

fn access_context(checks: &CheckCollaborators) -> ModelAccessContext<'_> {
    ModelAccessContext {
        view: Some(checks.view.as_ref()),
        global_model_aliases: &checks.global_model_aliases,
        compaction: None,
        provider: checks.provider.as_ref(),
        max_recurse_depth: 10,
    }
}

fn can_call(
    checks: &CheckCollaborators,
    grant: &ModelGrantPattern,
    object: ModelAccessObject,
    model: &RequestedModels,
) -> bool {
    can_object_call_model(model, grant, object, &access_context(checks), 0).is_allowed()
}

fn allowed(checks: &CheckCollaborators) -> bool {
    let grant = ModelGrantPattern {
        models: vec![String::from("chat")],
        team_id: None,
        team_model_aliases: BTreeMap::new(),
        key_model_aliases: BTreeMap::new(),
    };
    can_call(
        checks,
        &grant,
        ModelAccessObject::Key,
        &RequestedModels::One(String::from("short")),
    )
}

fn team_allowed(checks: &CheckCollaborators, model: &str) -> bool {
    let grant = ModelGrantPattern {
        models: vec![String::from("all-team-models")],
        team_id: Some(String::from("team-a")),
        team_model_aliases: BTreeMap::new(),
        key_model_aliases: BTreeMap::new(),
    };
    can_call(
        checks,
        &grant,
        ModelAccessObject::Team,
        &RequestedModels::One(model.to_owned()),
    )
}

fn replace_team_group(router: &ProxyRouter, group: &str, alias: &str) {
    let known = router
        .catalog_snapshot()
        .name_index
        .keys()
        .cloned()
        .collect();
    let mut indexes = router.indexes_snapshot();
    let indexes_mut = Arc::make_mut(&mut indexes);
    indexes_mut.aliases.clear();
    indexes_mut
        .aliases
        .insert(alias.to_owned(), AliasTarget::Name(group.to_owned()));
    let groups = vec![RoutingGroup {
        group_name: group.to_owned(),
        models: vec![String::from("chat")],
        routing_strategy: GroupStrategy::Routing(RoutingStrategy::SimpleShuffle),
        routing_strategy_args: None,
        model_priorities: None,
    }];
    indexes_mut.routing_groups =
        RoutingGroupIndex::build(groups, &known, &indexes_mut.alias_targets())
            .unwrap()
            .index;
    *router.indexes.write().unwrap() = indexes;
}

#[tokio::test]
async fn indexes_team_grant_follows_callable_groups_and_aliases() {
    let config = router_config();
    let state = state_for(&config);
    install_router_cell(&state, &config);
    let slot = &state.virtual_key_auth.central_ports;
    let tasks = TaskTracker::new();
    let ports = slot.install(&state, || None, &tasks).unwrap();
    let checks = &ports.collaborators;
    let router = slot
        .router
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .handle
        .get()
        .unwrap();
    replace_team_group(&router, "initial", "initial-alias");
    assert!(team_allowed(checks, "initial"));
    assert!(team_allowed(checks, "initial-alias"));
    assert!(
        checks
            .view
            .model_names()
            .contains(&String::from("initial-alias"))
    );
    assert!(!team_allowed(checks, "replacement"));
    assert!(!team_allowed(checks, "replacement-alias"));
    replace_team_group(&router, "replacement", "replacement-alias");
    assert!(!team_allowed(checks, "initial"));
    assert!(!team_allowed(checks, "initial-alias"));
    assert!(team_allowed(checks, "replacement"));
    assert!(team_allowed(checks, "replacement-alias"));
    assert!(
        checks
            .view
            .model_names()
            .contains(&String::from("replacement-alias"))
    );
}

#[tokio::test]
async fn indexes_restricted_key_follows_hidden_alias_and_retarget() {
    let config = router_config();
    let state = state_for(&config);
    install_router_cell(&state, &config);
    let slot = &state.virtual_key_auth.central_ports;
    let tasks = TaskTracker::new();
    let ports = slot.install(&state, || None, &tasks).unwrap();
    let checks = &ports.collaborators;
    assert!(!allowed(checks));
    let views = slot.router.lock().unwrap().clone().unwrap();
    let router = views.handle.get().unwrap();
    let hidden = AliasTarget::Item {
        model: Some(Json::Text(String::from("chat"))),
        hidden: Some(Json::Bool(true)),
    };
    let replace = |target| {
        let mut indexes = router.indexes_snapshot();
        Arc::make_mut(&mut indexes)
            .aliases
            .insert(String::from("short"), target);
        *router.indexes.write().unwrap() = indexes;
    };
    replace(hidden);
    assert!(allowed(checks));
    let groups = checks.serving.groups_for("short", None).await.unwrap();
    assert!(groups.contains("group-a"));
    assert!(!checks.view.model_names().contains(&String::from("short")));
    replace(AliasTarget::Name(String::from("restricted")));
    assert!(!allowed(checks));
}
