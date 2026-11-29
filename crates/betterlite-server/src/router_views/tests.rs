#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::reservation_cost::RouterModelInfo;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::prometheus::failure::RequestedModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_policy::response_retrieval::PolicyRouterView;

use crate::keepalive_interval::DeploymentLookup;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::tests::{
    TEAM_PUBLIC, TEAM_WILDCARD, install_team_deployments, load_config, model_id_of,
    router_from_config,
};
use crate::stream_keepalive::KeepaliveRouter;

use super::RouterViews;
use super::view::RouterView;

// The fixture router and one view onto it, both the same router.
fn fixture() -> (Arc<ProxyRouter>, RouterView) {
    let config = load_config();
    let router = Arc::new(router_from_config(&config, false));
    let view = RouterView {
        router: Arc::clone(&router),
    };
    (router, view)
}

// The same router with the two team deployments a database sync would install.
fn team_fixture() -> (Arc<ProxyRouter>, RouterView) {
    let config = load_config();
    let router = Arc::new(router_from_config(&config, false));
    install_team_deployments(&router);
    let view = RouterView {
        router: Arc::clone(&router),
    };
    (router, view)
}

#[test]
fn view_current_is_none_without_a_router() {
    let views = RouterViews {
        handle: Arc::new(RouterHandle::new(None)),
    };
    assert!(
        views
            .handle
            .get()
            .map(|router| RouterView { router })
            .is_none()
    );
}

#[test]
fn view_current_holds_the_installed_router() {
    let handle = Arc::new(RouterHandle::new(None));
    let views = RouterViews {
        handle: Arc::clone(&handle),
    };
    assert!(
        views
            .handle
            .get()
            .map(|router| RouterView { router })
            .is_none()
    );
    let config = load_config();
    assert!(handle.install(router_from_config(&config, true)));
    let view = views
        .handle
        .get()
        .map(|router| RouterView { router })
        .expect("the installed router has a view");
    assert!(view.is_recognized_model("chat"));
}

#[test]
fn view_model_list_reads_exact_names_aliases_and_the_wildcard() {
    let (_router, view) = fixture();
    let deployments = view.get_model_list("chat").expect("the exact rows read");
    assert_eq!(deployments.len(), 2);
    assert_eq!(
        deployments[0].backend_model.as_deref(),
        Some("openai/gpt-4o")
    );
    assert_eq!(
        deployments[1].backend_model.as_deref(),
        Some("azure/gpt-4o")
    );
    assert!(
        deployments
            .iter()
            .all(|deployment| deployment.model_id.is_some())
    );
    let aliased = view
        .get_model_list("chat-alias")
        .expect("the alias rows read");
    assert_eq!(aliased.len(), 2);
    let hidden = view
        .get_model_list("hidden-alias")
        .expect("a hidden alias still answers a named lookup");
    assert_eq!(hidden.len(), 2);
    assert!(
        view.get_model_list("not-a-model")
            .expect("the miss reads")
            .is_empty()
    );
    let wildcard = view
        .get_model_list("wild-gpt")
        .expect("the wildcard rows read");
    assert_eq!(wildcard.len(), 1);
    assert_eq!(
        wildcard[0].backend_model.as_deref(),
        Some("anthropic/claude-3-5-sonnet-20240620")
    );
}

#[test]
fn view_deployment_info_merges_the_backend_model_cost_entry() {
    let (router, view) = fixture();
    let id = model_id_of(&router, "openai/gpt-4o");
    let info = view
        .cached_deployment_model_info(&id, "openai/gpt-4o")
        .expect("the deployment info read succeeds")
        .expect("gpt-4o is in the bundled cost map");
    assert_eq!(
        info.get("litellm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
    assert_eq!(max_input_tokens(&info), Some(128000.0_f64));
    let unknown_backend = view
        .cached_deployment_model_info(&id, "no-such-backend-model")
        .expect("the miss reads");
    assert!(unknown_backend.is_none());
    let unknown_id = view
        .cached_deployment_model_info("missing-id", "openai/gpt-4o")
        .expect("an id outside the catalog still reads");
    assert!(unknown_id.is_some());
    let unpriced = view
        .cached_deployment_model_info("missing-id", "azure/gpt-realtime-whisper")
        .expect("a model without a token price still reads")
        .expect("the model is in the bundled cost map");
    assert_eq!(unpriced.get("input_cost_per_token"), Some(&Json::Null));
}

#[test]
fn view_model_group_info_aggregates_every_row() {
    let (_router, view) = fixture();
    let info = view
        .cached_model_group_info("chat")
        .expect("the group info read succeeds")
        .expect("the chat group resolves");
    assert_eq!(
        info.get("model_group"),
        Some(&Json::Text("chat".to_owned()))
    );
    let providers = match info.get("providers") {
        Some(Json::List(names)) => names.clone(),
        Some(Json::Null)
        | Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => Vec::new(),
    };
    assert_eq!(
        providers,
        vec![
            Json::Text("openai".to_owned()),
            Json::Text("azure".to_owned())
        ]
    );
    assert_eq!(max_input_tokens(&info), Some(128000.0_f64));
}

// A provider the cost map knows but a model it does not: the group still resolves, with no listed parameters.
const UNCATALOGED_CONFIG: &str = r#"
model_list:
  - model_name: uncataloged
    litellm_params:
      model: openai/not-in-the-cost-map
"#;

#[test]
fn view_group_info_reports_no_supported_params_without_a_catalog_entry() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(UNCATALOGED_CONFIG)
    .expect("the uncataloged config loads");
    let router = Arc::new(router_from_config(&config, false));
    let view = RouterView { router };
    let info = view
        .cached_model_group_info("uncataloged")
        .expect("the group info read succeeds")
        .expect("the group resolves");
    assert_eq!(
        info.get("supported_openai_params"),
        Some(&Json::List(Vec::new()))
    );
}

#[test]
fn view_model_group_info_is_none_for_an_unknown_or_hidden_group() {
    let (_router, view) = fixture();
    let missing = view
        .cached_model_group_info("not-a-group")
        .expect("the miss reads");
    assert!(missing.is_none());
    let hidden = view
        .cached_model_group_info("hidden-alias")
        .expect("the hidden alias reads");
    assert!(hidden.is_none());
}

#[test]
fn view_requested_model_catalog_separates_names_teams_and_patterns() {
    let (_router, view) = team_fixture();
    assert!(view.is_recognized_model("chat"));
    assert!(view.is_recognized_model("chat-alias"));
    assert!(view.is_recognized_model("cheap"));
    assert!(!view.is_recognized_model("wild-gpt"));
    assert!(!view.is_recognized_model(TEAM_PUBLIC));
    assert!(view.is_team_public_model(TEAM_PUBLIC));
    assert!(view.is_team_public_model(TEAM_WILDCARD));
    assert!(!view.is_team_public_model("wild-gpt"));
    assert!(!view.is_team_public_model("wild-*"));
    assert!(view.matches_pattern_route("wild-gpt"));
    assert!(!view.matches_pattern_route("plain-gpt"));
    assert!(view.matches_pattern_route("team-wild-x"));
    assert!(view.matches_pattern_route(TEAM_WILDCARD));
    assert!(!view.matches_pattern_route(TEAM_PUBLIC));
}

#[test]
fn view_policy_reads_the_deployment_group_and_the_alias_map() {
    let (router, view) = fixture();
    let id = model_id_of(&router, "azure/gpt-4o");
    assert_eq!(view.deployment_model_name(&id).as_deref(), Some("chat"));
    assert!(view.deployment_model_name("missing-id").is_none());
    let aliases = view.model_group_aliases();
    assert_eq!(aliases.len(), 2);
    assert!(aliases.contains(&("chat-alias".to_owned(), "chat".to_owned())));
    assert!(aliases.contains(&("hidden-alias".to_owned(), "chat".to_owned())));
}

#[test]
fn view_keepalive_reads_deployment_params_and_group_rows() {
    let (router, view) = fixture();
    let id = model_id_of(&router, "openai/gpt-4o");
    let params = view
        .deployment_params(&id)
        .expect("the deployment answers its params");
    assert_eq!(
        params.get("model"),
        Some(&JsonValue::String("openai/gpt-4o".to_owned()))
    );
    assert!(view.deployment_params("missing-id").is_none());
    let rows = view.group_deployments(Some("chat"));
    assert_eq!(rows.len(), 2);
    let wildcard = view.group_deployments(Some("wild-gpt"));
    assert_eq!(wildcard.len(), 1);
    assert_eq!(
        wildcard[0].get("model_name"),
        Some(&JsonValue::String("wild-gpt".to_owned()))
    );
    assert!(view.group_deployments(Some("not-a-model")).is_empty());
    assert_eq!(view.group_deployments(None).len(), 7);
}

#[test]
fn view_deployment_lookup_reads_the_same_group_rows() {
    let (_router, view) = fixture();
    let by_name = view.deployments_for("chat");
    assert_eq!(by_name, view.group_deployments(Some("chat")));
    assert_eq!(by_name.len(), 2);
    assert!(view.deployments_for("not-a-model").is_empty());
}

// The float-typed max_input_tokens the model info and the group info both carry.
fn max_input_tokens(info: &JsonObject) -> Option<f64> {
    match info.get("max_input_tokens") {
        Some(Json::Number(number)) => number.as_f64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
