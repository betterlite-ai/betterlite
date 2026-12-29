use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::{JsonObject, RegistrationEnvironment};
use betterlite_models::provider_model_sets::ProviderModelSet;
use betterlite_models::source::CatalogStore;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::deployment_pricing::register::register_deployment_pricing;
use futures_util::FutureExt as _;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;

use super::{candidates, group, parts, price, snapshot, swap};
use crate::proxy_router::construction::NO_FETCH;
use crate::proxy_router::model_info::{
    RouterMetadata, RouterModelInfo, RouterModelInfoLookup as _,
};
use crate::proxy_router::router::ProxyRouter;

const CACHE: &str = "cache_read_input_token_cost";
const TIER: &str = "input_cost_per_token_priority";
const MISTRAL: &str = r#"{"mistral/x":{"litellm_provider":"mistral","mode":"chat"}}"#;
const AZURE: &str = r#"[{"model_name":"service","litellm_params":{"model":"azure/x"},
    "model_info":{"id":"custom","input_cost_per_token":4}}]"#;

fn build(entries: &str, raw: &str) -> ProxyRouter {
    let store = Arc::new(CatalogStore::from(snapshot(raw)));
    ProxyRouter::build_over(parts(entries), store, RouterMetadata::CostMapOnly).unwrap()
}

fn registered(router: &ProxyRouter, id: &str) -> JsonObject {
    let registry = router.registry.lock().unwrap();
    let Json::Object(row) = &registry.model_cost[id] else {
        panic!("no registration under {id}");
    };
    row.clone()
}

fn check_cache(router: &ProxyRouter, provider: Option<&str>, expected: u64) {
    let info = router.model_info("azure/x", provider).unwrap();
    assert_eq!(info[CACHE], Json::Number(Number::from(expected)));
}

#[rstest]
#[case::inferred(AZURE, 2)]
#[case::declared(r#"[{"model_name":"service","litellm_params":{"model":"azure/x","custom_llm_provider":"openai"},
    "model_info":{"id":"custom","input_cost_per_token":4}}]"#, 3)]
fn follow_inferred_azure(#[case] entries: &str, #[case] rate: u64) {
    let router = build(entries, MISTRAL);
    swap(
        &router,
        r#"{
        "azure/x":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":2},
        "openai/azure/x":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":3}
    }"#,
    );
    let custom = registered(&router, "custom");
    assert_eq!(custom[CACHE], Json::Number(Number::from(rate)));
    assert_eq!(price(&custom), Decimal::from(4_u32));
    assert_eq!(group(&router, "service").unwrap().providers, ["openai"]);
    check_cache(&router, None, 2);
    check_cache(&router, Some("openai"), 3);
    check_cache(&router, None, 2);
    assert!(!router.cost_map_snapshot().entries.contains_key("mistral/x"));
}

#[test]
fn follow_bare_mistral() {
    let router = build(AZURE, "{}");
    swap(
        &router,
        r#"{
        "x":{"litellm_provider":"mistral","mode":"chat"},
        "azure/x":{"litellm_provider":"azure","mode":"chat","cache_read_input_token_cost":5}
    }"#,
    );
    let costs = router.costs();
    assert!(costs.snapshot.catalog.metadata("mistral/x").is_none());
    assert_eq!(
        costs.snapshot.catalog.metadata("x").unwrap().provider,
        "mistral"
    );
    assert_eq!(group(&router, "service").unwrap().providers, ["azure"]);
    assert_eq!(
        registered(&router, "custom")[CACHE],
        Json::Number(Number::from(5_u64))
    );
    check_cache(&router, None, 5);
}

fn fill_history(router: &ProxyRouter) {
    let count = router
        .costs()
        .history
        .values()
        .map(BTreeSet::len)
        .sum::<usize>();
    let mut registry = router.registry.lock().unwrap();
    let filler = (count..20_000)
        .map(|index| format!("old-{index}"))
        .collect();
    let set = ProviderModelSet::Groq;
    registry.provider_sets.sets.insert(set, filler);
    router.refresh_cost_map(&registry).unwrap();
    registry.provider_sets.sets.remove(&set);
    drop(registry);
    let full = router.costs();
    assert_eq!(
        full.history.values().map(BTreeSet::len).sum::<usize>(),
        20_000
    );
    assert!(full.history[&set].contains("old-19999"));
}

fn deployment(entries: &str) -> DeploymentSpec {
    let entry = parts(entries).entries.pop().unwrap();
    DeploymentSpec::new(
        entry.model_name,
        entry.litellm_params,
        entry.model_info,
        entry.extra,
        String::new,
    )
    .unwrap()
}

fn upsert(router: &ProxyRouter, entries: &str) {
    let spec = deployment(entries);
    let costs = router.costs();
    let lookup = RouterModelInfo {
        cost_map: &costs.map,
        resolution: &router.lookup.resolution(&costs.snapshot),
        hf: &router.hf,
        snapshot: &router.live_snapshot(),
        metadata: &RouterMetadata::CostMapOnly,
    };
    let environment = RegistrationEnvironment {
        lookup: &lookup,
        fetcher: &NO_FETCH,
        generalizations: &lookup.resolution.catalog.generalizations,
        bedrock_base_model: get_bedrock_base_model,
    };
    let pricing = PricingInputs {
        ptu_cost_attribution: false,
        is_strategy_router: |_| false,
    };
    let mut registry = router.registry.lock().unwrap();
    register_deployment_pricing(
        &mut registry,
        &spec.litellm_params,
        &spec.model_info,
        &environment,
        &pricing,
    )
    .now_or_never()
    .unwrap()
    .unwrap();
    router.refresh_cost_map(&registry).unwrap();
    drop(registry);
    let mut catalog = router.catalog.write().unwrap();
    Arc::make_mut(&mut catalog).push(spec);
}

#[test]
fn follow_case_variant_ids() {
    let router = build(
        r#"[
        {"model_name":"openrouter/*","litellm_params":{"model":"openrouter/*"},"model_info":{"id":"wild"}},
        {"model_name":"stable-group","litellm_params":{"model":"openrouter/stable"},
         "model_info":{"id":"night-id","litellm_provider":"openrouter","input_cost_per_token":1}}
    ]"#,
        r#"{"openrouter/fresh":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2}}"#,
    );
    upsert(
        &router,
        r#"[{"model_name":"fresh-group","litellm_params":{"model":"openrouter/fresh"},
        "model_info":{"id":"NIGHT-ID","off_peak_pricing":{"input_cost_per_token":1}}}]"#,
    );
    assert!(!router.cost_map_snapshot().entries.contains_key("NIGHT-ID"));
    let row = registered(&router, "night-id");
    assert_eq!(price(&row), Decimal::from(2_u32));
    assert_eq!(row["litellm_provider"], Json::Text("openrouter".to_owned()));
    assert!(row.contains_key("off_peak_pricing"));
    assert_eq!((router.inferred)("fresh").as_deref(), Some("openrouter"));
    fill_history(&router);
    upsert(
        &router,
        r#"[{"model_name":"extra","litellm_params":{"model":"openai/unrelated"},
        "model_info":{"id":"extra-id","litellm_provider":"openai"}}]"#,
    );
    let costs = router.costs();
    assert!(!costs.history.contains_key(&ProviderModelSet::Groq));
    let active = &costs.history[&ProviderModelSet::Openrouter];
    assert!(active.contains("stable"));
    assert!(active.contains("fresh"));
    assert!(active.contains("NIGHT-ID"));
    assert!(active.contains("night-id"));
    assert_eq!((router.inferred)("fresh").as_deref(), Some("openrouter"));
    assert_eq!(
        candidates(&router, "fresh"),
        BTreeSet::from(["wild".to_owned()])
    );
}

fn check_tier(router: &ProxyRouter, rate: u64) {
    let raw = format!(
        r#"{{
        "azure/x":{{"litellm_provider":"openai","mode":"chat","input_cost_per_token_priority":{rate},
                    "cache_read_input_token_cost":9}},
        "azure/deploy":{{"litellm_provider":"azure","mode":"chat","cache_read_input_token_cost":6}},
        "azure/other":{{"litellm_provider":"azure","mode":"chat","input_cost_per_token_priority":1}}
    }}"#
    );
    swap(router, &raw);
    let row = registered(router, "custom");
    assert_eq!(row[TIER], Json::Number(Number::from(rate)));
    assert_eq!(price(&row), Decimal::from(4_u32));
    assert_eq!(row[CACHE], Json::Number(Number::from(6_u64)));
    assert!(!router.cost_map_snapshot().entries.contains_key("mistral/x"));
    assert!(!registered(router, "azure/x").contains_key("id"));
}

#[rstest]
#[case::model_info(r#"[{"model_name":"service","litellm_params":{"model":"azure/deploy","base_model":"azure/other"},
    "model_info":{"base_model":"azure/x","id":"custom","input_cost_per_token":4}}]"#)]
#[case::parameters(
    r#"[{"model_name":"service","litellm_params":{"model":"azure/deploy","base_model":"azure/x"},
    "model_info":{"id":"custom","input_cost_per_token":4}}]"#
)]
fn follow_base_model_tier(#[case] entries: &str) {
    let router = build(entries, "{}");
    swap(&router, MISTRAL);
    fill_history(&router);
    check_tier(&router, 7);
    assert!(
        !router
            .costs()
            .history
            .values()
            .any(|names| names.contains("old-19999"))
    );
    check_tier(&router, 8);
}
