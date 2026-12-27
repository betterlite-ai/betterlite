use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_patterns::decision::{ModelAccessContext, can_object_call_model};
use betterlite_auth::auth_model_patterns::grant::ModelGrantPattern;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_error::proxy_error_types::ModelAccessObject;
use betterlite_models::decisions::Json;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use tokio_util::task::TaskTracker;

use super::{CheckCollaborators, install_router_cell, router_config, state_for};

fn allowed(checks: &CheckCollaborators) -> bool {
    let context = ModelAccessContext {
        view: Some(checks.view.as_ref()),
        global_model_aliases: &checks.global_model_aliases,
        compaction: None,
        provider: checks.provider.as_ref(),
        max_recurse_depth: 10,
    };
    let grant = ModelGrantPattern {
        models: vec![String::from("chat")],
        team_id: None,
        team_model_aliases: BTreeMap::new(),
        key_model_aliases: BTreeMap::new(),
    };
    let requested = RequestedModels::One(String::from("short"));
    can_object_call_model(&requested, &grant, ModelAccessObject::Key, &context, 0).is_allowed()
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
