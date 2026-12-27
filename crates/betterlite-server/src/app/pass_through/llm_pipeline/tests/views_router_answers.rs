use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels as _;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use super::support::{configured, installed};
use crate::app::pass_through::llm_pipeline::views::RouteViews;
use crate::state::ServerState;

const MODELS: &str = "model_list:\n  - model_name: gpt-route\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: deployment-key\n  - model_name: claude-*\n    litellm_params:\n      model: anthropic/*\n      api_key: deployment-key\n";
const TEAM_MODELS: &str = "model_list:\n  - model_name: gpt-route\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: deployment-key\n  - model_name: team-a-gpt\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_key: deployment-key\n  - model_name: paused\n    litellm_params:\n      model: openai/gpt-3.5-turbo\n      api_key: deployment-key\n";

fn views(state: &Arc<ServerState>) -> RouteViews {
    RouteViews {
        views: Arc::clone(&state.shared.router_views),
    }
}

// the config loader keeps no team or blocked model_info keys, so the router rows get them here
fn team_state() -> Arc<ServerState> {
    let state = configured(TEAM_MODELS);
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    let team = &mut parts.entries[1].model_info;
    team.insert("team_id".to_owned(), Json::Text("team-a".to_owned()));
    team.insert(
        "team_public_model_name".to_owned(),
        Json::Text("team-gpt".to_owned()),
    );
    parts.entries[2]
        .model_info
        .insert("blocked".to_owned(), Json::Bool(true));
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

#[test]
fn views_answer_each_router_question_from_the_installed_router() {
    let state = installed(MODELS);
    let views = views(&state);
    assert!(views.is_recognized_model("gpt-route"));
    assert!(!views.is_recognized_model("unknown"));
    assert!(views.model_names_has("gpt-route"));
    assert!(!views.model_names_has("gpt-4o"));
    assert!(views.deployment_names_has("openai/gpt-4o"));
    assert!(!views.deployment_names_has("gpt-route"));
    assert!(views.has_default_or_pattern());
    assert!(!views.pass_through_all_models());
    assert!(!views.team_public_model_names_has("gpt-route"));
}

#[test]
fn views_map_a_team_public_name_and_check_the_blocked_group() {
    let state = team_state();
    let views = views(&state);
    assert!(views.team_public_model_names_has("team-gpt"));
    assert_eq!(
        views.map_team_model("team-gpt", "team-a").as_deref(),
        Some("team-a-gpt")
    );
    assert_eq!(views.map_team_model("team-gpt", "team-b"), None);
    assert!(!views.has_default_or_pattern());
    assert!(views.all_blocked("paused", None));
    assert!(!views.all_blocked("gpt-route", None));
}

#[test]
fn views_answer_no_without_a_router() {
    let state = configured(MODELS);
    let views = views(&state);
    assert!(!views.is_recognized_model("gpt-route"));
    assert!(!views.model_names_has("gpt-route"));
    assert!(!views.deployment_names_has("openai/gpt-4o"));
    assert!(!views.has_default_or_pattern());
    assert_eq!(views.map_team_model("gpt-route", "team-a"), None);
    assert!(!views.all_blocked("gpt-route", None));
}
