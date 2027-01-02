#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_router::adaptive_classification::config::AdaptiveRouterPreferences;
use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::bandit_math::initial_cell;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::strategy_registration::registry::StrategyKey;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use rstest::rstest;
use rust_decimal::Decimal;

use super::catalog::{Admission, CatalogError, catalog_config, release};
use super::start;
use crate::routes::tests::{self as routes, state_for};
use crate::server::ServerError;
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::SharedStateError;
use crate::state::ServerState;

mod catalog_retries;
mod classifier_registration;
mod jev_registration;
mod live_strategies;
mod llm_v2_registration;

#[tokio::test]
async fn catalog_start_includes_db() {
    let startup = StartupOutputs::in_memory(&Arc::new(CatalogStore::bundled())).unwrap();
    let slot = Arc::clone(&startup.strategies);
    let state = routes::state_from(&config("model_list: []"), startup).await;
    assert!(Arc::ptr_eq(&slot, &state.shared.strategies));
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    parts.entries = serde_json::from_str(
        r#"[{"model_name":"small","litellm_params":{"model":"openai/gpt-4o-mini","output_cost_per_token":0.001,
                "tiered_pricing":[{"range":[0,100],"cache_creation_input_token_cost_above_1hr":0.002,"label":"standard"}]}},
            {"model_name":"from-db","model_info":{"id":"db-id","db_model":true},
             "litellm_params":{"model":"auto_router/adaptive_router","tags":["tenant"],
                "adaptive_router_config":{"available_models":["small"]}}}]"#,
    )
    .unwrap();
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    assert!(state.shared.strategies.get().is_none());
    start(&state).await.unwrap();
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    assert_eq!(published.adaptive.entries["from-db"][0].tags, ["tenant"]);
    let held = published.adaptive_snapshots();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].len(), 1);
    assert_eq!(held[0][0].router_name, "from-db");
    assert_eq!(held[0][0].available_models, ["small"]);
}

fn with_catalog(entries: &str) -> Arc<ServerState> {
    let state = state_for(&config("model_list: []"));
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    parts.entries = serde_json::from_str(entries).unwrap();
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

#[rstest]
#[case::database(true, "")]
#[case::file(false, "")]
#[case::unknown_path(true, r#","unknown_penalty_option":true"#)]
#[tokio::test]
async fn catalog_start_invalid_complexity_penalty(#[case] database: bool, #[case] extra: &str) {
    let state = with_complexity_catalog(database, extra, r#","tier_distance_penalty":-1.0"#);
    let result = start(&state).await;
    if database && extra.is_empty() {
        result.unwrap();
        assert_surviving_strategy(&state);
    } else {
        let ServerError::SharedState(SharedStateError::StrategyConfig(source)) =
            result.unwrap_err()
        else {
            panic!("expected the loader error");
        };
        if extra.is_empty() {
            let CatalogError::Config(ConfigError::InvalidScalar { path, .. }) = *source else {
                panic!("expected a typed scalar error");
            };
            assert_eq!(
                path,
                "model_list.1.litellm_params.complexity_router_config.tier_distance_penalty"
            );
        } else {
            let CatalogError::Config(ConfigError::Unsupported { paths }) = *source else {
                panic!("expected an unsupported configuration key");
            };
            assert_eq!(paths, ["model_list.1.model_info.unknown_penalty_option"]);
        }
        assert!(state.shared.strategies.get().is_none());
    }
}

fn with_complexity_catalog(database: bool, info: &str, settings: &str) -> Arc<ServerState> {
    with_catalog(&format!(
        r#"[{{"model_name":"good","model_info":{{"id":"a","db_model":true}},
              "litellm_params":{{"model":"auto_router/adaptive_router","adaptive_router_config":{{"available_models":["small"]}}}}}},
            {{"model_name":"complexity","model_info":{{"id":"b","db_model":{database}{info}}},
              "litellm_params":{{"model":"auto_router/complexity_router",
                "complexity_router_config":{{"tiers":{{"SIMPLE":"small","MEDIUM":"middle"}}{settings}}}}}}}]"#
    ))
}

fn assert_surviving_strategy(state: &ServerState) {
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 1);
    assert_eq!(catalog.id_index.get("a"), Some(&0));
    assert!(!catalog.id_index.contains_key("b"));
    let live = state.shared.strategies.get().unwrap();
    let held = live.registration.published.load().adaptive_snapshots();
    assert_eq!(held[0][0].router_name, "good");
}

#[rstest]
#[case::custom_dimension(
    r#","custom_dimensions":[{"name":"domain","weight":0.0,"keywords":["domain"]}]"#
)]
#[case::missing_base_threshold(r#","capability_classifier_config":{}"#)]
#[case::classifier_and_penalty(
    r#","capability_classifier_config":{},"tier_distance_penalty":-1.0"#
)]
#[tokio::test]
async fn catalog_start_isolates_malformed_complexity(#[case] settings: &str) {
    let state = with_catalog(&format!(
        r#"[{{"model_name":"good","model_info":{{"id":"a","db_model":true}},
              "litellm_params":{{"model":"auto_router/complexity_router",
                "complexity_router_config":{{"tiers":{{"SIMPLE":"small","MEDIUM":"middle"}}}}}}}},
            {{"model_name":"broken","model_info":{{"id":"b","db_model":true}},
              "litellm_params":{{"model":"auto_router/complexity_router",
                "complexity_router_config":{{"tiers":{{"SIMPLE":"small","MEDIUM":"middle"}}{settings}}}}}}}]"#
    ));
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 1);
    assert_eq!(catalog.id_index.get("a"), Some(&0));
    let live = state.shared.strategies.get().unwrap();
    let registered = live.registration.published.load();
    assert_eq!(registered.complexity.entries["good"].len(), 1);
}

#[tokio::test]
async fn catalog_start_keeps_strict_deserialization() {
    let state = with_complexity_catalog(false, "", r#","capability_classifier_config":{}"#);
    let ServerError::SharedState(SharedStateError::StrategyConfig(source)) =
        start(&state).await.unwrap_err()
    else {
        panic!("expected the loader error");
    };
    assert!(matches!(
        *source,
        CatalogError::Config(ConfigError::Yaml { .. })
    ));
    assert!(state.shared.strategies.get().is_none());
}

#[rstest]
#[case::malformed_row(r#","unknown_catalog_key":true"#, "", 1)]
#[case::subsequent_row("", r#","unknown_catalog_key":true"#, 2)]
#[tokio::test]
async fn catalog_start_rechecks_unsupported_paths_after_deserialization(
    #[case] malformed_info: &str,
    #[case] subsequent_info: &str,
    #[case] index: usize,
) {
    let state = with_catalog(&format!(
        r#"[{{"model_name":"good","model_info":{{"id":"a","db_model":true}},
          "litellm_params":{{"model":"auto_router/adaptive_router","adaptive_router_config":{{"available_models":["small"]}}}}}},
          {{"model_name":"broken","model_info":{{"id":"b","db_model":true{malformed_info}}},
           "litellm_params":{{"model":"auto_router/complexity_router","complexity_router_config":{{"capability_classifier_config":{{}}}}}}}},
          {{"model_name":"later","model_info":{{"id":"c","db_model":true{subsequent_info}}},
           "litellm_params":{{"model":"openai/gpt-4o"}}}}]"#
    ));
    let ServerError::SharedState(SharedStateError::StrategyConfig(source)) =
        start(&state).await.unwrap_err()
    else {
        panic!("expected the loader error");
    };
    let CatalogError::Config(ConfigError::Unsupported { paths }) = *source else {
        panic!("expected an unsupported configuration key");
    };
    assert_eq!(
        paths,
        [format!("model_list.{index}.model_info.unknown_catalog_key")]
    );
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 3);
    assert_eq!(catalog.id_index.get("b"), Some(&1));
    assert_eq!(catalog.id_index.get("c"), Some(&2));
    assert!(state.shared.strategies.get().is_none());
}

async fn assert_compaction_error(state: &Arc<ServerState>, index: usize) {
    let router = state.shared.router.get().unwrap();
    let original = router.catalog_snapshot();
    let ServerError::SharedState(SharedStateError::StrategyConfig(source)) =
        start(state).await.unwrap_err()
    else {
        panic!("expected the loader error");
    };
    let CatalogError::Config(ConfigError::Unsupported { paths }) = *source else {
        panic!("expected an unsupported compaction key");
    };
    assert_eq!(
        paths,
        [format!(
            "model_list.{index}.litellm_params.complexity_router_config.context_compaction.colour"
        )]
    );
    assert!(Arc::ptr_eq(&original, &router.catalog_snapshot()));
    assert!(state.shared.strategies.get().is_none());
}

#[rstest]
#[case::classifier(r#","capability_classifier_config":{}"#)]
#[case::penalty(r#","tier_distance_penalty":-1.0"#)]
#[tokio::test]
async fn catalog_start_checks_compaction_sibling(#[case] invalid: &str) {
    let settings = format!(r#"{invalid},"context_compaction":{{"colour":"red"}}"#);
    assert_compaction_error(&with_complexity_catalog(true, "", &settings), 1).await;
}

#[tokio::test]
async fn catalog_start_checks_compaction_after_conversion_failure() {
    let state = with_catalog(
        r#"[{"model_name":"classifier","model_info":{"id":"a","db_model":true},
            "litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"capability_classifier_config":{}}}},
            {"model_name":"penalty","model_info":{"id":"b","db_model":true},
            "litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tier_distance_penalty":-1.0}}},
            {"model_name":"compaction","model_info":{"id":"c","db_model":true},
            "litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"context_compaction":{"colour":"red"}}}}]"#,
    );
    assert_compaction_error(&state, 2).await;
}

#[rstest]
#[case::custom_dimension(
    r#"{"custom_dimensions":[{"name":"domain","weight":0.0,"keywords":["domain"]}]}"#
)]
#[case::missing_base_threshold(r#"{"capability_classifier_config":{}}"#)]
#[tokio::test]
async fn catalog_start_ignores_unused_complexity_config(#[case] unused: &str) {
    let state = with_catalog(&format!(
        r#"[{{"model_name":"good","model_info":{{"id":"a","db_model":true}},
          "litellm_params":{{"model":"auto_router/adaptive_router",
            "adaptive_router_config":{{"available_models":["small"]}},
            "complexity_router_config":{unused}}}}},
          {{"model_name":"small","model_info":{{"id":"b","db_model":true}},
           "litellm_params":{{"model":"openai/gpt-4o","complexity_router_config":{unused}}}}}]"#
    ));
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.id_index.get("a"), Some(&0));
    assert_eq!(catalog.id_index.get("b"), Some(&1));
    assert!(
        catalog.models[0]
            .litellm_params
            .contains_key("complexity_router_config")
    );
    let live = state.shared.strategies.get().unwrap();
    let held = live.registration.published.load().adaptive_snapshots();
    assert_eq!(held[0][0].router_name, "good");
}

#[tokio::test]
async fn catalog_start_accepts_complexity_extras() {
    let state = with_complexity_catalog(true, "", r#","custom_marker":true"#);
    start(&state).await.unwrap();
    let live = state.shared.strategies.get().unwrap();
    assert_eq!(
        live.registration.published.load().complexity.entries["complexity"].len(),
        1
    );
}

#[tokio::test]
async fn catalog_start_preserves_literal_database_id() {
    let state = with_catalog(
        r#"[{"model_name":"good","model_info":{"id":"os.environ/UNSET_DB_ID","db_model":true},
          "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.id_index.get("os.environ/UNSET_DB_ID"), Some(&0));
    let decoded = catalog_config(&catalog.models).unwrap();
    assert_eq!(
        decoded.model_list[0].model_info.id.as_deref(),
        Some("os.environ/UNSET_DB_ID")
    );
    let live = state.shared.strategies.get().unwrap();
    assert_eq!(
        live.registration.published.load().adaptive.entries["good"].len(),
        1
    );
}

#[tokio::test]
async fn catalog_start_bad_adaptive() {
    let state = with_catalog(
        r#"[{"model_name":"good","model_info":{"id":"a","db_model":true},
        "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}},
        {"model_name":"broken","model_info":{"id":"b","db_model":true},
        "litellm_params":{"model":"auto_router/adaptive_router"}},
        {"model_name":"good","model_info":{"id":"c","db_model":true},
        "litellm_params":{"model":"auto_router/adaptive_router"}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.id_index.get("a"), Some(&0));
    assert!(!catalog.id_index.contains_key("b"));
    assert_eq!(catalog.id_index.get("c"), Some(&1));
    let live = state.shared.strategies.get().unwrap();
    let snapshots = live.registration.published.load().adaptive_snapshots();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0][0].router_name, "good");
}

#[tokio::test]
async fn catalog_start_missing_models() {
    let state = with_catalog(
        r#"[{"model_name":"good","model_info":{"id":"a","db_model":true},
              "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}},
            {"model_name":"broken","model_info":{"id":"b","db_model":true},
              "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"weights":{"quality":0.6,"cost":0.4}}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 1);
    assert_eq!(catalog.id_index.get("a"), Some(&0));
    assert!(!catalog.id_index.contains_key("b"));
    let live = state.shared.strategies.get().unwrap();
    let held = live.registration.published.load().adaptive_snapshots();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0][0].router_name, "good");
}

#[tokio::test]
async fn catalog_start_deferred_fields() {
    let state = with_catalog(
        r#"[{"model_name":"small","model_info":{"id":"backend","db_model":true,
               "adaptive_router_preferences":{"strengths":[]}},"litellm_params":{"model":"openai/gpt-4o"}},
            {"model_name":"good","model_info":{"id":"a","db_model":true},
               "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["middle"]}}},
            {"model_name":"good","model_info":{"id":"duplicate","db_model":true},
               "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"weights":{}}}},
            {"model_name":"bad","model_info":{"id":"consumer","db_model":true},
               "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 3);
    assert_eq!(catalog.id_index.get("backend"), Some(&0));
    assert_eq!(catalog.id_index.get("duplicate"), Some(&2));
    assert!(!catalog.id_index.contains_key("consumer"));
    let live = state.shared.strategies.get().unwrap();
    let held = live.registration.published.load().adaptive_snapshots();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0][0].available_models, ["middle"]);
}

#[tokio::test]
async fn catalog_start_unknown_path() {
    let state = with_catalog(
        r#"[{"model_name":"broken","model_info":{"id":"a","db_model":true},
            "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"weights":{}}}},
            {"model_name":"other","model_info":{"id":"b","db_model":true,"unknown_catalog_key":"private"},
            "litellm_params":{"model":"openai/gpt-4o"}}]"#,
    );
    let error = start(&state).await.unwrap_err();
    let ServerError::SharedState(SharedStateError::StrategyConfig(source)) = error else {
        panic!("expected an unsupported configuration key");
    };
    let CatalogError::Config(ConfigError::Unsupported { paths }) = *source else {
        panic!("expected a typed unsupported path");
    };
    assert_eq!(paths, ["model_list.1.model_info.unknown_catalog_key"]);
    assert_eq!(
        state
            .shared
            .router
            .get()
            .unwrap()
            .catalog_snapshot()
            .models
            .len(),
        2
    );
}

#[tokio::test]
async fn catalog_start_strict_models() {
    let state = with_catalog(
        r#"[{"model_name":"configured","model_info":{"id":"file"},
            "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"weights":{}}}}]"#,
    );
    let error = start(&state).await.unwrap_err();
    let ServerError::SharedState(SharedStateError::StrategyConfig(source)) = error else {
        panic!("expected the loader error");
    };
    assert!(matches!(
        *source,
        CatalogError::Config(ConfigError::Yaml { .. })
    ));
    assert!(state.shared.strategies.get().is_none());
}

#[tokio::test]
async fn catalog_start_occupied_slot() {
    let state = with_catalog(
        r#"[{"model_name":"choice","model_info":{"id":"first","db_model":true},
            "litellm_params":{"model":"auto_router/adaptive_router","tags":["blue"],
            "adaptive_router_config":{"available_models":["small"],"weights":{"quality":0.6,"cost":0.4}}}},
            {"model_name":"choice","model_info":{"id":"second","db_model":true},
            "litellm_params":{"model":"auto_router/adaptive_router","tags":["blue"],
            "adaptive_router_config":{"available_models":["middle"],"weights":{"quality":0.6,"cost":0.6}}}},
            {"model_name":"choice","model_info":{"id":"other","db_model":true},
            "litellm_params":{"model":"auto_router/adaptive_router","tags":["green"],
            "adaptive_router_config":{"available_models":["middle"],"weights":{"quality":0.6,"cost":0.6}}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.id_index.get("first"), Some(&0));
    assert_eq!(catalog.id_index.get("second"), Some(&1));
    assert!(!catalog.id_index.contains_key("other"));
    let live = state.shared.strategies.get().unwrap();
    let held = live.registration.published.load().adaptive_snapshots();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].len(), 1);
    assert_eq!(held[0][0].available_models, ["small"]);
}

#[tokio::test]
async fn catalog_start_occupied_placement() {
    let state = with_catalog(
        r#"[{"model_name":"small","model_info":{"id":"backend","db_model":true,
                "adaptive_router_preferences":{"quality_tier":4}},"litellm_params":{"model":"openai/gpt-4o"}},
            {"model_name":"choice","model_info":{"id":"placement","db_model":true},
                "litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{
                    "tiers":{"SIMPLE":"small","MEDIUM":"middle"},"adaptive":true,"deployment_affinity":false}}},
            {"model_name":"choice","model_info":{"id":"dedicated","db_model":true},
                "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["middle"]}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 3);
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    assert_eq!(published.complexity.entries["choice"].len(), 1);
    let held = published.adaptive_snapshots();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].len(), 1);
    assert_eq!(held[0][0].available_models, ["middle"]);
}

#[tokio::test]
async fn catalog_start_unused_prefs() {
    let state = with_catalog(
        r#"[{"model_name":"unused","model_info":{"id":"unrelated","db_model":true,
                "adaptive_router_preferences":{"quality_tier":4}},"litellm_params":{"model":"openai/gpt-4o"}},
            {"model_name":"small","model_info":{"id":"first","db_model":true},"litellm_params":{"model":"openai/gpt-4o"}},
            {"model_name":"small","model_info":{"id":"later","db_model":true,
                "adaptive_router_preferences":{"quality_tier":4}},"litellm_params":{"model":"openai/gpt-4o-mini"}},
            {"model_name":"static","model_info":{"id":"tiers","db_model":true},
                "litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{
                    "tiers":{"SIMPLE":"unused","MEDIUM":"small"},"adaptive":false,"deployment_affinity":false}}},
            {"model_name":"choice","model_info":{"id":"valid","db_model":true},
                "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 5);
    assert_eq!(catalog.id_index.get("unrelated"), Some(&0));
    assert_eq!(catalog.id_index.get("later"), Some(&2));
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    assert_eq!(published.complexity.entries["static"].len(), 1);
    let held = published.adaptive_snapshots();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0][0].router_name, "choice");
}

#[tokio::test]
async fn catalog_start_bad_preference() {
    let state = with_catalog(
        r#"[{"model_name":"small","model_info":{"id":"backend","db_model":true,
                "adaptive_router_preferences":{"quality_tier":4}},"litellm_params":{"model":"openai/gpt-4o"}},
            {"model_name":"good","model_info":{"id":"valid","db_model":true},
                "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["middle"]}}},
            {"model_name":"bad","model_info":{"id":"consumer","db_model":true},
                "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}},
            {"model_name":"tiers","model_info":{"id":"placement","db_model":true},
                "litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{
                    "tiers":{"SIMPLE":"small","MEDIUM":"middle"},"adaptive":true}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.id_index.get("backend"), Some(&0));
    assert_eq!(catalog.id_index.get("valid"), Some(&1));
    assert!(!catalog.id_index.contains_key("consumer"));
    assert!(!catalog.id_index.contains_key("placement"));
    let live = state.shared.strategies.get().unwrap();
    let held = live.registration.published.load().adaptive_snapshots();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0][0].router_name, "good");
}

#[tokio::test]
async fn catalog_start_bad_weights() {
    let state = with_catalog(
        r#"[{"model_name":"small","model_info":{"id":"backend"},"litellm_params":{"model":"openai/gpt-4o"}},
            {"model_name":"bad","model_info":{"id":"invalid","db_model":true},
            "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{
                "available_models":["small"],"weights":{"quality":0.6,"cost":0.6}}}},
            {"model_name":"good","model_info":{"id":"valid","db_model":true},
            "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{
                "available_models":["small"],"weights":{"quality":0.6,"cost":0.4}}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.id_index.get("backend"), Some(&0));
    assert_eq!(catalog.id_index.get("valid"), Some(&1));
    assert!(!catalog.id_index.contains_key("invalid"));
    let live = state.shared.strategies.get().unwrap();
    let snapshots = live.registration.published.load().adaptive_snapshots();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0][0].router_name, "good");
}

#[tokio::test]
async fn catalog_start_strict_weights() {
    let state = with_catalog(
        r#"[{"model_name":"configured","model_info":{"id":"file","db_model":false},
            "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{
                "available_models":["small"],"weights":{"quality":0.6,"cost":0.6}}}}]"#,
    );
    let ServerError::StrategyRegistration(error) = start(&state).await.unwrap_err() else {
        panic!("expected invalid adaptive weights");
    };
    assert!(matches!(*error, RegistrationError::AdaptiveConfig(_)));
    assert!(state.shared.strategies.get().is_none());
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.id_index.get("file"), Some(&0));
}

#[tokio::test]
async fn catalog_start_strict_adaptive() {
    let state = with_catalog(
        r#"[{"model_name":"configured","model_info":{"id":"a"},
        "litellm_params":{"model":"auto_router/adaptive_router"}}]"#,
    );
    let error = start(&state).await.unwrap_err();
    assert!(matches!(error, ServerError::StrategyRegistration(_)));
    assert!(state.shared.strategies.get().is_none());
}

#[tokio::test]
async fn catalog_start_surviving_facts() {
    let state = with_catalog(
        r#"[{"model_name":"choice","model_info":{"id":"auto","db_model":true},
        "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}},
        {"model_name":"small","model_info":{"id":"bad","db_model":true,"input_cost_per_token":9,
         "adaptive_router_preferences":{"quality_tier":1}},"litellm_params":{"model":"auto_router/quality_router"}},
        {"model_name":"small","model_info":{"id":"ok","db_model":true,"input_cost_per_token":2,
         "adaptive_router_preferences":{"quality_tier":3}},"litellm_params":{"model":"openai/gpt-4o"}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert!(!catalog.id_index.contains_key("bad"));
    let live = state.shared.strategies.get().unwrap();
    let snapshots = live.registration.published.load().adaptive_snapshots();
    let choice = &snapshots[0][0];
    assert_eq!(
        choice.model_costs,
        [("small".to_owned(), Decimal::from(2_i32))]
    );
    let preferences = AdaptiveRouterPreferences {
        quality_tier: 3,
        strengths: Vec::new(),
    };
    let expected = initial_cell(&preferences, RequestType::General).unwrap();
    let general = choice
        .cells
        .iter()
        .find(|cell| cell.request_type == RequestType::General)
        .unwrap();
    assert_eq!(general.alpha.to_bits(), expected.alpha.to_bits());
}

#[tokio::test]
async fn catalog_start_quality_facts() {
    let state = with_catalog(
        r#"[{"model_name":"chooser","model_info":{"id":"a","db_model":true},
          "litellm_params":{"model":"auto_router/quality_router",
            "quality_router_config":{"available_models":["small"],"default_model":"small"}}},
          {"model_name":"small","model_info":{"id":"invalid","db_model":true},
          "litellm_params":{"model":"auto_router/quality_router"}},
          {"model_name":"small","model_info":{"id":"valid","db_model":true,
            "litellm_routing_preferences":{"quality_tier":3}},
          "litellm_params":{"model":"openai/gpt-4o"}},
          {"model_name":"missing","model_info":{"id":"bad-ref","db_model":true},
          "litellm_params":{"model":"auto_router/quality_router",
            "quality_router_config":{"available_models":["absent"],"default_model":"small"}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.id_index.get("a"), Some(&0));
    assert_eq!(catalog.id_index.get("valid"), Some(&1));
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    assert_eq!(published.quality.entries["chooser"].len(), 1);
}

#[tokio::test]
async fn catalog_start_duplicate_facts() {
    let state = with_catalog(
        r#"[{"model_name":"judge","model_info":{"id":"first","db_model":true,
                "litellm_routing_preferences":{"quality_tier":3}},
              "litellm_params":{"model":"auto_router/quality_router","tags":["blue"],
                "quality_router_config":{"available_models":[],"default_model":"small"}}},
            {"model_name":"judge","model_info":{"id":"duplicate","db_model":true},
              "litellm_params":{"model":"auto_router/quality_router","tags":["blue"],
                "quality_router_config":{"available_models":["missing"],"default_model":"large"}}},
            {"model_name":"chooser","model_info":{"id":"dependent","db_model":true},
              "litellm_params":{"model":"auto_router/quality_router",
                "quality_router_config":{"available_models":["judge"],"default_model":"judge"}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.id_index.get("first"), Some(&0));
    assert_eq!(catalog.id_index.get("dependent"), Some(&1));
    assert!(!catalog.id_index.contains_key("duplicate"));
    let live = state.shared.strategies.get().unwrap();
    let registered = live.registration.published.load_full();
    assert_eq!(registered.quality.entries["judge"].len(), 1);
    assert_eq!(registered.quality.entries["chooser"].len(), 1);
}

#[tokio::test]
async fn catalog_start_quality_slots() {
    let state = with_catalog(
        r#"[{"model_name":"judge","model_info":{"id":"missing-default","db_model":true},
              "litellm_params":{"model":"auto_router/quality_router","tags":["blue"]}},
            {"model_name":"judge","model_info":{"id":"blue","db_model":true},
              "litellm_params":{"model":"auto_router/quality_router","tags":["blue"],
                "quality_router_config":{"default_model":"small"}}},
            {"model_name":"judge","model_info":{"id":"green","db_model":true},
              "litellm_params":{"model":"auto_router/quality_router","tags":["green"],
                "quality_router_config":{"default_model":"large"}}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.id_index.get("blue"), Some(&0));
    assert_eq!(catalog.id_index.get("green"), Some(&1));
    let live = state.shared.strategies.get().unwrap();
    let registered = live.registration.published.load_full();
    let tagged = &registered.quality.entries["judge"];
    assert_eq!(tagged.len(), 2);
    assert_eq!(tagged[0].tags, ["blue"]);
    assert_eq!(tagged[1].tags, ["green"]);
}

#[tokio::test]
async fn catalog_start_drops_duplicate() {
    let state = with_catalog(
        r#"[{"model_name":"judge","model_info":{"id":"first","db_model":true},
          "litellm_params":{"model":"auto_router/quality_router","tags":["blue"],
            "quality_router_config":{"available_models":[],"default_model":"small"}}},
            {"model_name":"judge","model_info":{"id":"second","db_model":true},
          "litellm_params":{"model":"auto_router/quality_router","tags":["blue"],
            "quality_router_config":{"available_models":[],"default_model":"large"}}},
            {"model_name":"ordinary","model_info":{"id":"third","db_model":true},
          "litellm_params":{"model":"openai/gpt-4o"}},
            {"model_name":"broken","model_info":{"id":"fourth","db_model":true},
          "litellm_params":{"model":"auto_router/adaptive_router"}},
            {"model_name":"routes","model_info":{"id":"sem","db_model":true},
          "litellm_params":{"model":"auto_router/semantic",
              "auto_router_config":"{\"routes\":[{\"name\":\"ordinary\",\"utterances\":[\"hello\"]}]}",
              "auto_router_default_model":"ordinary","auto_router_embedding_model":"embed"}}]"#,
    );
    start(&state).await.unwrap();
    let snapshot = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(snapshot.models.len(), 3);
    assert_eq!(snapshot.id_index.get("first"), Some(&0));
    assert!(!snapshot.id_index.contains_key("second"));
    assert_eq!(snapshot.id_index.get("third"), Some(&1));
    assert!(!snapshot.id_index.contains_key("fourth"));
    assert_eq!(snapshot.id_index.get("sem"), Some(&2));
    let live = state.shared.strategies.get().unwrap();
    let registered = live.registration.published.load_full();
    assert_eq!(registered.quality.entries["judge"].len(), 1);
    assert_eq!(registered.quality.entries["judge"][0].tags, ["blue"]);
    assert_eq!(registered.semantic.entries["routes"].len(), 1);
}

fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

#[tokio::test]
async fn catalog_start_keeps_key_errors() {
    let state = with_catalog(
        r#"[{"model_name":"from-db","model_info":{"unknown_catalog_key":"private"},
             "litellm_params":{"model":"auto_router/adaptive_router",
             "adaptive_router_config":{"available_models":["small"]}}}]"#,
    );
    let error = start(&state).await.unwrap_err();
    assert!(!error.to_string().contains("private"));
    assert!(
        error
            .to_string()
            .contains("model_list.0.model_info.unknown_catalog_key")
    );
    let ServerError::SharedState(SharedStateError::StrategyConfig(source)) = error else {
        panic!("expected a catalog config error");
    };
    let CatalogError::Config(ConfigError::Unsupported { paths }) = *source else {
        panic!("expected the original unsupported paths");
    };
    assert!(
        paths
            .iter()
            .any(|path| path == "model_list.0.model_info.unknown_catalog_key")
    );
    assert!(state.shared.strategies.get().is_none());
}

#[tokio::test]
async fn catalog_start_next_backend() {
    let state = with_catalog(
        r#"[{"model_name":"choice","model_info":{"id":"consumer","db_model":true},
              "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}},
            {"model_name":"small","model_info":{"id":"quality","db_model":true,
              "adaptive_router_preferences":{"quality_tier":4}},"litellm_params":{"model":"auto_router/quality_router"}},
            {"model_name":"small","model_info":{"id":"backend","db_model":true,
              "adaptive_router_preferences":{"quality_tier":3}},"litellm_params":{"model":"openai/gpt-4o"}}]"#,
    );
    start(&state).await.unwrap();
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.id_index.get("consumer"), Some(&0));
    assert_eq!(catalog.id_index.get("backend"), Some(&1));
    let live = state.shared.strategies.get().unwrap();
    let snapshots = live.registration.published.load().adaptive_snapshots();
    assert_eq!(snapshots.len(), 1);
    let choice = &snapshots[0][0];
    assert_eq!(choice.router_name, "choice");
    let preferences = AdaptiveRouterPreferences {
        quality_tier: 3,
        strengths: Vec::new(),
    };
    let expected = initial_cell(&preferences, RequestType::General).unwrap();
    let general = choice
        .cells
        .iter()
        .find(|cell| cell.request_type == RequestType::General)
        .unwrap();
    assert_eq!(general.alpha.to_bits(), expected.alpha.to_bits());
    assert_eq!(general.beta.to_bits(), expected.beta.to_bits());
}

const VACANT_SLOT: &str = r#"[{"model_name":"choice","model_info":{"id":"owner","db_model":true},
      "litellm_params":{"model":"auto_router/adaptive_router","tags":["blue"],
        "adaptive_router_config":{"available_models":["small"]}}},
    {"model_name":"choice","model_info":{"id":"duplicate","db_model":true},
      "litellm_params":{"model":"auto_router/adaptive_router","tags":["blue"],
        "adaptive_router_config":{"available_models":["small"],"weights":{"quality":0.6,"cost":0.6}}}}]"#;

const JUDGE: &str = r#"{"model":"auto_router/quality_router",
    "quality_router_config":{"available_models":[],"default_model":"small"}}"#;

const BANDIT: &str = r#"{"model":"auto_router/adaptive_router",
    "adaptive_router_config":{"available_models":["small"]}}"#;

const PLACEMENT: &str = r#"{"model":"auto_router/complexity_router","complexity_router_config":
    {"tiers":{"SIMPLE":"small","MEDIUM":"middle"},"adaptive":true,"deployment_affinity":false}}"#;

// The owner holds the slot at start, so its malformed duplicate stays in the catalog until the owner is released.
async fn vacant_slot(delete: bool) -> Arc<ServerState> {
    let state = with_catalog(VACANT_SLOT);
    start(&state).await.unwrap();
    let router = state.shared.router.get().unwrap();
    let mut catalog = (*router.catalog_snapshot()).clone();
    let owner = if delete {
        let removed = catalog.remove("owner", 0).unwrap();
        *router.catalog.write().unwrap() = Arc::new(catalog);
        removed
    } else {
        catalog.models[0].clone()
    };
    release(state.shared.strategies.get().unwrap(), &owner);
    state
}

fn database_row(name: &str, id: &str, params: &str) -> DeploymentSpec {
    let info = format!(r#"{{"id":"{id}","db_model":true}}"#);
    DeploymentSpec::new(
        name.to_owned(),
        serde_json::from_str(params).unwrap(),
        serde_json::from_str(&info).unwrap(),
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

#[tokio::test]
async fn quality_upsert_after_delete() {
    let state = vacant_slot(true).await;
    let live = state.shared.strategies.get().unwrap();
    let published = state.shared.router.get().unwrap().catalog_snapshot();
    let judge = database_row("judge", "judge", JUDGE);
    Admission::default()
        .admit(live, &published, &judge)
        .unwrap();
    let registered = live.registration.published.load_full();
    assert_eq!(registered.quality.entries["judge"].len(), 1);
    let slot = StrategyKey {
        model_name: "choice".to_owned(),
        tags: vec!["blue".to_owned()],
    };
    assert!(!registered.adaptive.contains(&slot));
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.id_index.get("duplicate"), Some(&0));
    assert!(!catalog.id_index.contains_key("owner"));
}

#[rstest]
#[case::incoming_router(true, "bandit", "bandit", BANDIT)]
#[case::incoming_placement(true, "tiered", "tiered", PLACEMENT)]
#[case::replaced_router(false, "judge", "owner", JUDGE)]
#[tokio::test]
async fn admission_runs_adaptive_pass(
    #[case] delete: bool,
    #[case] name: &str,
    #[case] id: &str,
    #[case] params: &str,
) {
    let state = vacant_slot(delete).await;
    let live = state.shared.strategies.get().unwrap();
    let published = state.shared.router.get().unwrap().catalog_snapshot();
    let row = database_row(name, id, params);
    let error = Admission::default()
        .admit(live, &published, &row)
        .unwrap_err();
    assert!(matches!(
        error,
        CatalogError::Registration(RegistrationError::AdaptiveConfig(_))
    ));
    assert!(
        live.registration
            .published
            .load()
            .quality
            .entries
            .is_empty()
    );
}

const OWNER: &str = r#"{"model_name":"choice","model_info":{"id":"owner","db_model":true},
    "litellm_params":{"model":"auto_router/adaptive_router","adaptive_router_config":{"available_models":["small"]}}}"#;

async fn unsupported_paths(rows: &[&str]) -> Vec<String> {
    let state = with_catalog(&format!("[{}]", rows.join(",")));
    let ServerError::SharedState(SharedStateError::StrategyConfig(source)) =
        start(&state).await.unwrap_err()
    else {
        panic!("expected the loader error");
    };
    let CatalogError::Config(ConfigError::Unsupported { paths }) = *source else {
        panic!("expected an unsupported configuration key");
    };
    assert!(state.shared.strategies.get().is_none());
    paths
}

fn duplicate_router(object: &str) -> String {
    format!(
        r#"{{"model_name":"choice","model_info":{{"id":"duplicate","db_model":true}},
          "litellm_params":{{"model":"auto_router/adaptive_router","adaptive_router_config":{object}}}}}"#
    )
}

fn unused_backend(preferences: &str) -> String {
    format!(
        r#"{{"model_name":"unused","model_info":{{"id":"backend","db_model":true,"adaptive_router_preferences":{preferences}}},
          "litellm_params":{{"model":"openai/gpt-4o"}}}}"#
    )
}

#[tokio::test]
async fn catalog_start_config_path() {
    let duplicate = duplicate_router(r#"{"fallback_model":"small"}"#);
    assert_eq!(
        unsupported_paths(&[OWNER, &duplicate]).await,
        ["model_list.1.litellm_params.adaptive_router_config.?.fallback_model"]
    );
}

#[tokio::test]
async fn catalog_start_preference_path() {
    let backend = unused_backend(r#"{"confidence":0.9}"#);
    assert_eq!(
        unsupported_paths(&[OWNER, &backend]).await,
        ["model_list.1.model_info.adaptive_router_preferences.?.confidence"]
    );
}

#[rstest]
#[case::nested_weights(
    duplicate_router(r#"{"weights":{"quality":0.6,"cost":0.4,"bias":1}}"#),
    "model_list.1.litellm_params.adaptive_router_config.?.weights.?.bias"
)]
#[case::malformed_weights(
    duplicate_router(r#"{"weights":"heavy","fallback_model":"small"}"#),
    "model_list.1.litellm_params.adaptive_router_config.?.fallback_model"
)]
#[case::malformed_strengths(
    unused_backend(r#"{"strengths":"coding","confidence":0.9}"#),
    "model_list.1.model_info.adaptive_router_preferences.?.confidence"
)]
#[case::malformed_models(
    duplicate_router(
        r#"{"available_models":"small","weights":{"quality":0.6,"cost":0.4,"bias":1}}"#
    ),
    "model_list.1.litellm_params.adaptive_router_config.?.weights.?.bias"
)]
#[case::unresolved_weight(
    duplicate_router(
        r#"{"weights":{"quality":"os.environ/BETTERLITE_B10716_UNSET_WEIGHT","cost":0.4,"bias":1}}"#
    ),
    "model_list.1.litellm_params.adaptive_router_config.?.weights.?.bias"
)]
#[tokio::test]
async fn catalog_start_deferred_unknown_key(#[case] row: String, #[case] path: &str) {
    assert_eq!(unsupported_paths(&[OWNER, &row]).await, [path]);
}
