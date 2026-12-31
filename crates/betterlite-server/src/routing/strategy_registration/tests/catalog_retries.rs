use betterlite_config::loader::ConfigError;
use betterlite_router::adaptive_classification::config::AdaptiveRouterPreferences;
use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::bandit_math::initial_cell;
use rstest::rstest;

use super::with_catalog;
use crate::routing::strategy_registration::catalog::CatalogError;
use crate::routing::strategy_registration::start;
use crate::server::ServerError;
use crate::server::shared_state::SharedStateError;

#[tokio::test]
async fn catalog_start_backend_error_index() {
    let state = with_catalog(
        r#"[{"model_name":"configured","model_info":{"id":"file"},
              "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}},
            {"model_name":"small","model_info":{"id":"backend","db_model":true,
              "adaptive_router_preferences":{"quality_tier":"os.environ/BETTERLITE_B10716_UNSET_TIER"}},
              "litellm_params":{"model":"openai/gpt-4o"}}]"#,
    );
    let ServerError::SharedState(SharedStateError::StrategyConfig(source)) =
        start(&state).await.unwrap_err()
    else {
        panic!("expected the loader error");
    };
    let CatalogError::Config(ConfigError::MissingEnvironment { path, .. }) = *source else {
        panic!("expected the backend's unset preference");
    };
    assert_eq!(
        path,
        "model_list.1.model_info.adaptive_router_preferences.quality_tier"
    );
    assert!(state.shared.strategies.get().is_none());
}

#[rstest]
#[case::invalid_weights(
    r#""tiers":{"SIMPLE":"big","MEDIUM":"big"},"adaptive_weights":{"quality":0.6,"cost":0.6}"#
)]
#[case::empty_pool(r#""tiers":{"SIMPLE":[],"MEDIUM":"big"}"#)]
#[tokio::test]
async fn catalog_start_next_complexity(#[case] invalid: &str) {
    let state = with_catalog(&format!(
        r#"[{{"model_name":"choice","model_info":{{"id":"consumer","db_model":true}},
              "litellm_params":{{"model":"auto_router/adaptive_router","adaptive_router_config":{{"available_models":["small"]}}}}}},
            {{"model_name":"small","model_info":{{"id":"tiers","db_model":true,"adaptive_router_preferences":{{"quality_tier":4}}}},
              "litellm_params":{{"model":"auto_router/complexity_router","complexity_router_config":{{
                {invalid},"adaptive":true,"deployment_affinity":false}}}}}},
            {{"model_name":"big","model_info":{{"id":"big","db_model":true,"adaptive_router_preferences":{{"quality_tier":4}}}},
              "litellm_params":{{"model":"openai/gpt-4o"}}}},
            {{"model_name":"small","model_info":{{"id":"backend","db_model":true,"adaptive_router_preferences":{{"quality_tier":3}}}},
              "litellm_params":{{"model":"openai/gpt-4o-mini"}}}}]"#
    ));
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 3);
    assert!(!catalog.id_index.contains_key("tiers"));
    assert_eq!(catalog.id_index.get("consumer"), Some(&0));
    assert_eq!(catalog.id_index.get("backend"), Some(&2));
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    assert!(published.complexity.entries.is_empty());
    let snapshots = published.adaptive_snapshots();
    assert_eq!(snapshots.len(), 1);
    let preferences = AdaptiveRouterPreferences {
        quality_tier: 3,
        strengths: Vec::new(),
    };
    let expected = initial_cell(&preferences, RequestType::General).unwrap();
    let general = snapshots[0][0]
        .cells
        .iter()
        .find(|cell| cell.request_type == RequestType::General)
        .unwrap();
    assert_eq!(general.alpha.to_bits(), expected.alpha.to_bits());
}

#[tokio::test]
async fn catalog_start_quality_after_adaptive() {
    let state = with_catalog(
        r#"[{"model_name":"chooser","model_info":{"id":"chooser","db_model":true},
              "litellm_params":{"model":"auto_router/quality_router",
                "quality_router_config":{"available_models":["small"],"default_model":"small"}}},
            {"model_name":"small","model_info":{"id":"broken","db_model":true},
              "litellm_params":{"model":"auto_router/adaptive_router"}},
            {"model_name":"small","model_info":{"id":"valid","db_model":true,
              "litellm_routing_preferences":{"quality_tier":3}},"litellm_params":{"model":"openai/gpt-4o"}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.id_index.get("chooser"), Some(&0));
    assert_eq!(catalog.id_index.get("valid"), Some(&1));
    let live = state.shared.strategies.get().unwrap();
    assert_eq!(
        live.registration.published.load().quality.entries["chooser"].len(),
        1
    );
}
