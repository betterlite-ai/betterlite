use std::collections::HashMap;
use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_model_sets::ProviderModelSet;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot as Deployments;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::GroupSources;
use futures_util::FutureExt as _;
use rust_decimal::Decimal;
use serde_json::Number;

use super::load_config;
use crate::proxy_router::model_info::{InstalledRouter, RouterModelInfoLookup as _};
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;

const PRICE: &str = "input_cost_per_token";
const UPDATED: &str = r#"{
    "gpt-4o":{"litellm_provider":"openai","mode":"chat","input_cost_per_token":7,"cache_read_input_token_cost":2},
    "new-backend":{"litellm_provider":"anthropic","mode":"chat","supports_fast_mode":true}
}"#;

fn snapshot(raw: &str) -> Arc<CatalogSnapshot> {
    let bytes = raw.as_bytes();
    Arc::new(CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(bytes, UnknownFields::Warn).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(bytes).unwrap()),
        provenance: CatalogProvenance::default(),
    })
}

fn parts(entries: &str) -> RouterParts {
    let mut parts = RouterParts::from_config(&load_config(), false, RouterConstruction::default());
    parts.entries = serde_json::from_str(entries).unwrap();
    parts.generated_ids.clear();
    parts.routing_groups = None;
    parts
}

fn swap(router: &ProxyRouter, raw: &str) {
    let next = snapshot(raw);
    router.lookup.model_cost.store(Arc::clone(&next));
    router.follow(&next).unwrap();
}

fn group(router: &ProxyRouter, name: &str) -> Option<ModelGroupInfo> {
    let current = router.lookup.model_cost.load();
    let installed = InstalledRouter::over(router, &current);
    let catalog = Deployments {
        catalog: &installed.snapshot,
    };
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&installed.snapshot, &indexes);
    let resolution = &installed.resolution;
    let costs = router.costs();
    let sources = GroupSources {
        deployment_info: &installed.metadata(&catalog),
        providers: &ContextProviderResolver { resolution },
        parameters: &ChatParams {
            resolution,
            cost_map: &costs.map,
        },
        cost_map: &costs.map,
        fast_mode_catalog: &costs.fast_mode,
    };
    queries
        .cached_model_group_info(&sources, name, &mut ModelCostKeys::default())
        .now_or_never()
        .unwrap()
        .unwrap()
}

fn price(info: &JsonObject) -> Decimal {
    let Json::Number(value) = &info[PRICE] else {
        panic!("missing token price");
    };
    value.to_string().parse().unwrap()
}

#[test]
fn follow_replaces_bundled_prices_and_clears_the_metadata_cache() {
    let router = ProxyRouter::build(parts("[]")).unwrap();
    let before = router.model_info("gpt-4o", None).unwrap();
    let old = router.cost_map_snapshot();
    assert!(old.entries.contains_key("gpt-4o-mini"));
    assert_ne!(before[PRICE], Json::Number(Number::from(7_u64)));
    {
        let mut registry = router.registry.lock().unwrap();
        registry.keys.generation = 12;
        registry.keys.lowercase_index = Some(HashMap::new());
    }
    swap(&router, UPDATED);
    let after = router.model_info("gpt-4o", None).unwrap();
    assert_eq!(price(&after), Decimal::from(7_u32));
    assert!(
        !router
            .cost_map_snapshot()
            .entries
            .contains_key("gpt-4o-mini")
    );
    assert!(old.entries.contains_key("gpt-4o-mini"));
    let registry = router.registry.lock().unwrap();
    assert_eq!(registry.keys.generation, 0);
    assert!(registry.keys.lowercase_index.is_none());
    assert!(registry.provider_sets.sets[&ProviderModelSet::Anthropic].contains("new-backend"));
    assert!(
        registry.provider_sets.sets[&ProviderModelSet::OpenAiChatCompletion]
            .contains("gpt-4o-mini")
    );
}

#[test]
fn follow_reapplies_the_deployment_price_with_the_new_cache_rate() {
    let configured = parts(
        r#"[{
        "model_name":"paid","litellm_params":{"model":"gpt-4o"},
        "model_info":{"id":"paid-id","input_cost_per_token":4}
    }]"#,
    );
    let router = ProxyRouter::build(configured).unwrap();
    swap(&router, UPDATED);
    assert_eq!(
        group(&router, "paid").unwrap().input_cost_per_token,
        Some(Decimal::from(4_u32))
    );
    assert_eq!(
        price(&router.model_info("gpt-4o", None).unwrap()),
        Decimal::from(7_u32)
    );
    let registry = router.registry.lock().unwrap();
    let Json::Object(row) = &registry.model_cost["paid-id"] else {
        panic!("the deployment price was lost");
    };
    assert_eq!(price(row), Decimal::from(4_u32));
    assert_eq!(
        row["cache_read_input_token_cost"],
        Json::Number(Number::from(2_u64))
    );
    assert!(registry.runtime_registered.is_empty());
}

#[test]
fn follow_recomputes_cached_group_info_and_fast_mode() {
    let initial = snapshot(
        r#"{"new-backend":{"litellm_provider":"anthropic","mode":"chat","input_cost_per_token":3}}"#,
    );
    let store = Arc::new(CatalogStore::from(initial));
    let configured = parts(r#"[{"model_name":"fast","litellm_params":{"model":"new-backend"}}]"#);
    let router = ProxyRouter::build_over(configured, Arc::clone(&store)).unwrap();
    assert!(Arc::ptr_eq(&router.lookup.model_cost, &store));
    let before = group(&router, "fast").unwrap();
    assert_eq!(before.input_cost_per_token, Some(Decimal::from(3_u32)));
    assert!(!before.supports_fast_mode);
    swap(&router, UPDATED);
    assert!(group(&router, "fast").unwrap().supports_fast_mode);
}

#[test]
fn follow_strips_custom_rates_on_strategy_routers() {
    let configured = parts(
        r#"[{
        "model_name":"strategy","litellm_params":{"model":"gpt-4o"},
        "model_info":{"id":"strategy-id","input_cost_per_token":4}
    }]"#,
    );
    let router = ProxyRouter::build(configured).unwrap();
    let mut catalog = (*router.catalog_snapshot()).clone();
    catalog.models[0].litellm_params.insert(
        "model".to_owned(),
        Json::Text("auto_router/complexity_router".to_owned()),
    );
    *router.catalog.write().unwrap() = Arc::new(catalog);
    swap(&router, UPDATED);
    let registry = router.registry.lock().unwrap();
    let Json::Object(row) = &registry.model_cost["strategy-id"] else {
        panic!("the strategy registration was lost");
    };
    assert!(!row.contains_key(PRICE));
}

#[test]
fn follow_retries_unresolved_config_until_the_provider_is_known() {
    let configured = parts(
        r#"[{"model_name":"waiting","litellm_params":{"model":"new-backend"},"model_info":{"id":"waiting-id"}}]"#,
    );
    let router = ProxyRouter::build_over(configured, Arc::default()).unwrap();
    assert!(group(&router, "waiting").is_none());
    swap(&router, "{}");
    assert_eq!(router.catalog_snapshot().provider_unresolved.len(), 1);
    assert!(group(&router, "waiting").is_none());
    swap(&router, UPDATED);
    let active = router.catalog_snapshot();
    assert!(active.provider_unresolved.is_empty());
    assert_eq!(active.id_index.get("waiting-id"), Some(&0));
    assert_eq!(group(&router, "waiting").unwrap().providers, ["anthropic"]);
    swap(&router, UPDATED);
    assert_eq!(router.catalog_snapshot().models.len(), 1);
}

#[test]
fn follow_replays_only_current_deployments_then_persisted_overrides() {
    let configured = parts(
        r#"[
        {"model_name":"old","litellm_params":{"model":"gpt-4o"},"model_info":{"id":"gone"}},
        {"model_name":"bad","litellm_params":{"model":"gpt-4o"},"model_info":{"id":"broken"}},
        {"model_name":"live","litellm_params":{"model":"gpt-4o"},"model_info":{"id":"live-id","input_cost_per_token":3,"max_tokens":88}}
    ]"#,
    );
    let router = ProxyRouter::build(configured).unwrap();
    let mut catalog = (*router.catalog_snapshot()).clone();
    catalog.remove("gone", 0).unwrap();
    catalog.models[0].litellm_params.clear();
    *router.catalog.write().unwrap() = Arc::new(catalog);
    let overrides = JsonObject::from_iter([(PRICE.to_owned(), Json::Number(Number::from(9_u64)))]);
    router
        .registry
        .lock()
        .unwrap()
        .runtime_registered
        .insert("live-id".to_owned(), overrides);
    swap(&router, UPDATED);
    let registry = router.registry.lock().unwrap();
    assert!(!registry.model_cost.contains_key("gone"));
    assert!(!registry.model_cost.contains_key("broken"));
    let Json::Object(row) = &registry.model_cost["live-id"] else {
        panic!("the valid row after the malformed row was lost");
    };
    assert_eq!(price(row), Decimal::from(9_u32));
    assert_eq!(row["max_tokens"], Json::Number(Number::from(88_u64)));
}
