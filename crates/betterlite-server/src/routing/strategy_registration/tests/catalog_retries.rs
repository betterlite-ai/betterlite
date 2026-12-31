use betterlite_config::loader::ConfigError;
use betterlite_models::decisions::Json;
use betterlite_router::adaptive_classification::config::AdaptiveRouterPreferences;
use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::bandit_math::initial_cell;
use rstest::rstest;

use super::{JUDGE, database_row, with_catalog};
use crate::routing::strategy_registration::catalog::{Admission, CatalogError};
use crate::routing::strategy_registration::start;
use crate::server::ServerError;
use crate::server::shared_state::SharedStateError;
use crate::state::ServerState;

const CONFIGURED: &str = r#"{"model_name":"configured","model_info":{"id":"file"},
    "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}}"#;

const UNSET_TIER: &str = r#"{"model_name":"small","model_info":{"id":"backend","db_model":true,
    "adaptive_router_preferences":{"quality_tier":"os.environ/BETTERLITE_B10716_UNSET_TIER"}},
    "litellm_params":{"model":"openai/gpt-4o"}}"#;

// Its absent available model rejects it on its own, before the consumer reads the next small.
const QUALITY_SMALL: &str = r#"{"model_name":"small","model_info":{"id":"quality","db_model":true,
    "adaptive_router_preferences":{"quality_tier":4}},
    "litellm_params":{"model":"auto_router/quality_router",
      "quality_router_config":{"available_models":["absent"],"default_model":"small"}}}"#;

#[rstest]
#[case::direct(&[CONFIGURED, UNSET_TIER], 1)]
#[case::after_rejected_row(&[CONFIGURED, QUALITY_SMALL, UNSET_TIER], 2)]
#[tokio::test]
async fn catalog_start_backend_error_index(#[case] rows: &[&str], #[case] index: usize) {
    let state = with_catalog(&format!("[{}]", rows.join(",")));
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
        format!("model_list.{index}.model_info.adaptive_router_preferences.quality_tier")
    );
    assert!(state.shared.strategies.get().is_none());
}

fn quality_with_models(models: &str) -> String {
    format!(
        r#"{{"model_name":"small","model_info":{{"id":"quality","db_model":true,
    "adaptive_router_preferences":{{"quality_tier":4}}}},
    "litellm_params":{{"model":"auto_router/quality_router",
      "quality_router_config":{{"available_models":{models},"default_model":"small"}}}}}}"#
    )
}

#[rstest]
#[case::absent_model(QUALITY_SMALL.to_owned())]
#[case::self_listed(quality_with_models(r#"["small"]"#))]
#[case::failing_consumer_listed_first(quality_with_models(r#"["choice","small"]"#))]
#[case::consumer_masks_absent_model(quality_with_models(r#"["choice","absent"]"#))]
#[tokio::test]
async fn catalog_start_next_quality(#[case] quality: String) {
    let state = with_catalog(&format!(
        r#"[{{"model_name":"choice","model_info":{{"id":"consumer","db_model":true}},
              "litellm_params":{{"model":"auto_router/adaptive_router","adaptive_router_config":{{"available_models":["small"]}}}}}},
            {quality},
            {{"model_name":"small","model_info":{{"id":"backend","db_model":true,"adaptive_router_preferences":{{"quality_tier":3}}}},
              "litellm_params":{{"model":"openai/gpt-4o-mini"}}}}]"#
    ));
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.id_index.get("consumer"), Some(&0));
    assert_eq!(catalog.id_index.get("backend"), Some(&1));
    assert_tier_three(&state);
}

#[tokio::test]
async fn admission_unsupported_index() {
    let state = with_catalog(&format!(
        r#"[{{"model_name":"judge","model_info":{{"id":"judge","db_model":true}},"litellm_params":{JUDGE}}},
            {{"model_name":"small","model_info":{{"id":"backend","db_model":true,"adaptive_router_preferences":{{"quality_tier":3}}}},
              "litellm_params":{{"model":"openai/gpt-4o"}}}}]"#
    ));
    start(&state).await.unwrap();
    let live = state.shared.strategies.get().unwrap();
    let mut published = (*state.shared.router.get().unwrap().catalog_snapshot()).clone();
    let preferences: Json = serde_json::from_str(r#"{"quality_tier":3,"confidence":0.9}"#).unwrap();
    let info = &mut published.models[1].model_info;
    info.insert("adaptive_router_preferences".to_owned(), preferences);
    // Replacing the judge at index 0 puts the backend first in the probe the loader reads.
    let judge = database_row("judge", "judge", JUDGE);
    let error = Admission::default()
        .admit(live, &published, &judge)
        .unwrap_err();
    let CatalogError::Config(ConfigError::Unsupported { paths }) = error else {
        panic!("expected the backend's unsupported preference");
    };
    assert_eq!(
        paths,
        ["model_list.1.model_info.adaptive_router_preferences.?.confidence"]
    );
}

fn assert_tier_three(state: &ServerState) {
    let live = state.shared.strategies.get().unwrap();
    let snapshots = live.registration.published.load().adaptive_snapshots();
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
    assert!(
        live.registration
            .published
            .load()
            .complexity
            .entries
            .is_empty()
    );
    assert_tier_three(&state);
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
