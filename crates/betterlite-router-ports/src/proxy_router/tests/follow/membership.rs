use std::{borrow::Cow, collections::BTreeSet, ptr::addr_eq, sync::Arc};

use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::decisions::Json;
use betterlite_models::identity::azure::is_non_openai_azure_model;
use betterlite_models::model_registration::{
    JsonObject, ModelInfoLookup as _, ModelRegistry, RegistrationEnvironment,
};
use betterlite_models::provider_model_sets::ProviderModelSet as Set;
use betterlite_models::source::CatalogStore;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::deployment_pricing::register::register_deployment_pricing;
use betterlite_router::static_eligibility::tokens::TokenLimits as _;
use futures_util::FutureExt as _;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;

use super::{candidates, group, parts, price, snapshot, swap};
use crate::proxy_router::construction::NO_FETCH;
use crate::proxy_router::model_info::{
    InstalledRouter, RouterMetadata, RouterModelInfo, RouterModelInfoLookup as _,
};
use crate::proxy_router::parameters::pricing_input;
use crate::proxy_router::pre_call_inputs::RouterTokenLimits;
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::{History, Memberships, live_keys};

mod registration;

const CACHE: &str = "cache_read_input_token_cost";
const TIER: &str = "input_cost_per_token_priority";
const MISTRAL: &str = r#"{"mistral/x":{"litellm_provider":"mistral","mode":"chat"}}"#;
const COHERE: &str = r#"{"x":{"litellm_provider":"cohere_chat","mode":"chat"}}"#;
const AZURE: &str = r#"[{"model_name":"service","litellm_params":{"model":"azure/x"},
    "model_info":{"id":"custom","input_cost_per_token":4}}]"#;

fn build(entries: &str, raw: &str) -> ProxyRouter {
    let catalog = Arc::new(CatalogStore::from(snapshot(raw)));
    ProxyRouter::build_over(parts(entries), catalog, RouterMetadata::CostMapOnly).unwrap()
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
    assert!(info.contains_key("key"));
    assert_eq!(info[CACHE], number(expected));
}

fn number(value: u64) -> Json {
    Json::Number(Number::from(value))
}

fn total(router: &ProxyRouter) -> usize {
    router.costs().history.values().map(BTreeSet::len).sum()
}

fn infers(router: &ProxyRouter, model: &str, provider: &str) -> bool {
    (router.inferred)(model).as_deref() == Some(provider)
}

fn routes_wild(router: &ProxyRouter, model: &str) {
    let expected = BTreeSet::from(["wild".to_owned()]);
    assert_eq!(candidates(router, model), expected);
}

#[rstest]
#[case::inferred(AZURE, 2)]
#[case::declared(r#"[{"model_name":"service","litellm_params":{"model":"azure/x","custom_llm_provider":"openai"},
    "model_info":{"id":"custom","input_cost_per_token":4}}]"#, 3)]
fn follow_inferred_azure(#[case] entries: &str, #[case] rate: u64) {
    let router = build(entries, MISTRAL);
    let raw = r#"{"azure/x":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":2},
        "openai/azure/x":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":3}}"#;
    swap(&router, raw);
    let custom = registered(&router, "custom");
    assert_eq!(custom[CACHE], number(rate));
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
    let raw = r#"{"x":{"litellm_provider":"mistral","mode":"chat"},
        "azure/x":{"litellm_provider":"azure","mode":"chat","cache_read_input_token_cost":5}}"#;
    swap(&router, raw);
    let costs = router.costs();
    assert!(costs.snapshot.catalog.metadata("mistral/x").is_none());
    assert!(costs.providers.catalog.metadata("mistral/x").is_none());
    let bare = costs.snapshot.catalog.metadata("x").unwrap();
    assert_eq!(bare.provider, "mistral");
    assert_eq!(group(&router, "service").unwrap().providers, ["azure"]);
    assert_eq!(registered(&router, "custom")[CACHE], number(5));
    check_cache(&router, None, 5);
}

fn fill_history(router: &ProxyRouter) {
    let remaining = total(router)..20_000;
    let mut registry = router.registry.lock().unwrap();
    let filler = remaining.map(|index| format!("old-{index}")).collect();
    let set = Set::Groq;
    registry.provider_sets.sets.insert(set, filler);
    router.refresh_cost_map(&registry).unwrap();
    registry.provider_sets.sets.remove(&set);
    drop(registry);
    assert_eq!(total(router), 20_000);
    assert!(router.costs().history[&set].contains("old-19999"));
}

fn deployment(entries: &str) -> DeploymentSpec {
    let entry = parts(entries).entries.pop().unwrap();
    let (name, params, info) = (entry.model_name, entry.litellm_params, entry.model_info);
    DeploymentSpec::new(name, params, info, entry.extra, String::new).unwrap()
}

fn upsert(router: &ProxyRouter, entries: &str) {
    let spec = deployment(entries);
    let costs = router.costs();
    let lookup = RouterModelInfo {
        cost_map: &costs.map,
        resolution: &router.lookup.resolution(&costs.snapshot),
        hf: &router.hf,
        snapshot: &router.live_snapshot(),
        metadata: &router.metadata,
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
    let params = &spec.litellm_params;
    let info = &spec.model_info;
    let registration =
        register_deployment_pricing(&mut registry, params, info, &environment, &pricing);
    registration.now_or_never().unwrap().unwrap();
    router.refresh_cost_map(&registry).unwrap();
    drop(registry);
    let mut catalog = router.catalog.write().unwrap();
    Arc::make_mut(&mut catalog).push(spec);
}

#[test]
fn follow_case_variant_ids() {
    let entries = r#"[{"model_name":"openrouter/*","litellm_params":{"model":"openrouter/*"},"model_info":{"id":"wild"}},
        {"model_name":"stable-group","litellm_params":{"model":"openrouter/stable"},
         "model_info":{"id":"night-id","litellm_provider":"openrouter","input_cost_per_token":1}}]"#;
    let initial = r#"{"openrouter/fresh":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2},
            "old-openai":{"litellm_provider":"openai","mode":"chat"}}"#;
    let router = build(entries, initial);
    upsert(&router, &NIGHT.replace("night-id", "NIGHT-ID"));
    assert!(!router.cost_map_snapshot().entries.contains_key("NIGHT-ID"));
    let row = registered(&router, "night-id");
    assert_eq!(price(&row), Decimal::from(2_u32));
    assert_eq!(row["litellm_provider"], Json::Text("openrouter".to_owned()));
    assert!(row.contains_key("off_peak_pricing"));
    assert_eq!((router.inferred)("fresh").as_deref(), Some("openrouter"));
    fill_history(&router);
    let extra = r#"[{"model_name":"extra","litellm_params":{"model":"openai/unrelated"},
        "model_info":{"id":"extra-id","litellm_provider":"openai"}}]"#;
    upsert(&router, extra);
    let costs = router.costs();
    assert!(!costs.history.contains_key(&Set::Groq));
    assert_eq!((router.inferred)("extra-id").as_deref(), Some("openai"));
    assert_eq!((router.inferred)("old-openai").as_deref(), Some("openai"));
    let active = &costs.history[&Set::Openrouter];
    let names = ["stable", "fresh", "NIGHT-ID", "night-id"];
    assert!(names.into_iter().all(|name| active.contains(name)));
    assert_eq!((router.inferred)("fresh").as_deref(), Some("openrouter"));
    routes_wild(&router, "fresh");
}

fn check_tier(router: &ProxyRouter, rate: u64) {
    let raw = format!(
        r#"{{"azure/x":{{"litellm_provider":"openai","mode":"chat","input_cost_per_token_priority":{rate},
                    "cache_read_input_token_cost":9}},
        "azure/deploy":{{"litellm_provider":"azure","mode":"chat","cache_read_input_token_cost":6}},
        "azure/other":{{"litellm_provider":"azure","mode":"chat","input_cost_per_token_priority":1}}}}"#
    );
    swap(router, &raw);
    let row = registered(router, "custom");
    assert_eq!(row[TIER], number(rate));
    assert_eq!(price(&row), Decimal::from(4_u32));
    assert_eq!(row[CACHE], number(6));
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
    let history = &router.costs().history;
    assert!(!history.values().any(|names| names.contains("old-19999")));
    check_tier(&router, 8);
}

#[test]
fn follow_declared_azure_price() {
    let entries = r#"[{"model_name":"custom-group","litellm_params":{"model":"azure/x","custom_llm_provider":"azure"},
        "model_info":{"id":"custom","input_cost_per_token":4}}]"#;
    let router = build(entries, MISTRAL);
    let raw = r#"{"azure/x":{"litellm_provider":"azure","mode":"chat","cache_read_input_token_cost":6},
        "azure/azure/x":{"litellm_provider":"azure","mode":"chat","cache_read_input_token_cost":7}}"#;
    swap(&router, raw);
    assert_eq!(registered(&router, "custom")[CACHE], number(6));
    assert_eq!(registered(&router, "azure/azure/x")[CACHE], number(7));
    assert!(router.model_info("azure/x", None).is_none());
    check_cache(&router, Some("azure"), 6);
}

fn overlapping_router() -> ProxyRouter {
    let entries = r#"[{"model_name":"outer","litellm_params":{"model":"azure/x"},
         "model_info":{"id":"outer-id","input_cost_per_token":3}},
        {"model_name":"inner","litellm_params":{"model":"azure/mistral/x"}},
        {"model_name":"chat","litellm_params":{"model":"cohere/mistral/x"}},
        {"model_name":"text","litellm_params":{"model":"cohere/x"},
         "model_info":{"id":"plain","input_cost_per_token":1}}]"#;
    let router = build(entries, MISTRAL);
    swap(&router, &COHERE.replace('x', "mistral/x"));
    fill_history(&router);
    let prices = r#"{"azure/x":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":4},
        "azure/mistral/x":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":5},
        "cohere/mistral/x":{"litellm_provider":"cohere_chat","mode":"chat","cache_read_input_token_cost":7},
        "cohere/x":{"litellm_provider":"cohere","mode":"chat","cache_read_input_token_cost":6}}"#;
    swap(&router, prices);
    router
}

#[test]
fn follow_overlapping_prefixes() {
    let router = overlapping_router();
    assert_eq!(group(&router, "outer").unwrap().providers, ["openai"]);
    assert_eq!(group(&router, "inner").unwrap().providers, ["openai"]);
    assert_eq!(group(&router, "chat").unwrap().providers, ["cohere_chat"]);
    assert_eq!(group(&router, "text").unwrap().providers, ["cohere"]);
    assert!(router.costs().providers.catalog.metadata("x").is_none());
    assert!(infers(&router, "cohere/mistral/x", "cohere_chat"));
    assert_eq!((router.inferred)("cohere/x").as_deref(), Some("cohere"));
    let plain = router.model_info("cohere/x", None).unwrap();
    assert_eq!(plain[CACHE], number(6));
    assert_eq!(registered(&router, "plain")[CACHE], plain[CACHE]);
    assert!((router.inferred)("x").is_none());
    check_cache(&router, None, 4);
    let nested = router.model_info("azure/mistral/x", None).unwrap();
    assert_eq!(nested[CACHE], number(5));
    let chat = router.model_info("cohere/mistral/x", None).unwrap();
    assert_eq!(chat[CACHE], number(7));
}

#[test]
fn follow_overlap_registration() {
    let router = overlapping_router();
    assert_eq!(group(&router, "outer").unwrap().providers, ["openai"]);
    let catalog = router.catalog_snapshot();
    let installed = InstalledRouter::new(&router);
    assert!(Arc::ptr_eq(&installed.snapshot, &catalog));
    drop(installed);
    let params = &catalog.models[catalog.id_index["outer-id"]].litellm_params;
    assert!(!params.contains_key("custom_llm_provider"));
    assert_eq!(params["model"], Json::Text("azure/x".to_owned()));
    let map = router.cost_map_snapshot();
    assert!(!map.entries.contains_key("openai/azure/x"));
    let row = registered(&router, "outer-id");
    assert_eq!(row[CACHE], number(4));
    assert_eq!(price(&row), Decimal::from(3_u32));
}

#[test]
fn follow_overlap_defaults() {
    let router = build(AZURE, MISTRAL);
    let raw = r#"{"mistral/x":{"litellm_provider":"cohere_chat","mode":"chat"},
        "azure/x":{"litellm_provider":"openai","mode":"chat"},"fallback_generalizations":{"rules":[{"pattern":"^azure/x$",
            "model_info":{"cache_read_input_token_cost":8},"fill_missing_for_providers":["openai"]}]}}"#;
    swap(&router, raw);
    check_cache(&router, None, 8);
    assert_eq!(registered(&router, "custom")[CACHE], number(8));
}

#[test]
fn follow_alias_and_bare_order() {
    let openai = r#"{"x":{"litellm_provider":"openai","mode":"chat"}}"#;
    let router = build(AZURE, openai);
    let raw = r#"{"chat":{"litellm_provider":"cohere_chat","mode":"chat","aliases":["x"]},
        "unrelated":{"litellm_provider":"openai","mode":"chat","aliases":["ordinary"]},
        "azure/x":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":3}}"#;
    swap(&router, raw);
    assert_eq!(group(&router, "service").unwrap().providers, ["openai"]);
    assert_eq!((router.inferred)("x").as_deref(), Some("openai"));
    let catalog = &router.costs().providers.catalog;
    assert_eq!(catalog.metadata("x").unwrap().model, "chat");
    assert!(infers(&router, "cohere/ordinary", "cohere"));
    assert!(infers(&router, "cohere/x", "cohere_chat"));
    check_cache(&router, None, 3);
    let anthropic = r#"{"x":{"litellm_provider":"anthropic","mode":"chat"}}"#;
    swap(&router, anthropic);
    assert_eq!((router.inferred)("x").as_deref(), Some("openai"));
    assert!(infers(&router, "cohere/x", "cohere_chat"));
    assert!(router.model_info("x", None).is_none());
}

#[test]
fn follow_exact_ids_and_prefixes() {
    let raw = r#"{"id":{"litellm_provider":"openrouter"},"ID":{"litellm_provider":"anthropic"}}"#;
    let router = build("[]", raw);
    let mut catalog = DeploymentCatalog::default();
    let responses = NIGHT.replace("fresh", "responses/keep");
    let drop_key = NIGHT.replace("fresh", "drop").replace("night-id", "ID");
    let other = r#"[{"model_name":"other","litellm_params":{"model":"cohere/sample"},
        "model_info":{"id":"broken"}}]"#;
    catalog.push(deployment(&responses.replace("night-id", "id")));
    catalog.push(deployment(&drop_key));
    catalog.push(deployment(other));
    let mut malformed = deployment(AZURE);
    malformed.litellm_params.clear();
    catalog.push(malformed);
    let costs = router.costs();
    let registry = ModelRegistry::default();
    let active = live_keys(&catalog, &costs.history, &registry, &costs.map.vertex);
    let names = ["keep", "responses/keep", "openrouter/keep", "sample"];
    assert!(names.into_iter().all(|name| active.contains(name)));
    assert!(!active.contains("drop"));
    assert!(!active.contains("custom"));
}

#[test]
fn follow_history_bounds() {
    let mut history = History {
        sets: Memberships::new(),
        count: 19_998,
        bytes: 0x01FF_FFFD,
    };
    let provider = Set::Openrouter;
    assert!(history.insert(provider, "\u{e9}"));
    assert!(history.insert(provider, "\u{e9}"));
    assert_eq!(history.bytes, 0x01FF_FFFF);
    assert!(!history.insert(Set::Cohere, "\u{e9}"));
    assert!(history.insert(provider, "a"));
    assert_eq!(history.count, 20_000);
    assert_eq!(history.bytes, 0x0200_0000);
    assert!(history.insert(provider, "a"));
    assert!(!history.insert(provider, ""));
    assert_eq!(history.sets[&provider].len(), 2);
    history.count = 20_001;
    assert!(!history.insert(provider, ""));
}

#[test]
fn follow_pricing_cache_clear() {
    let router = build(AZURE, MISTRAL);
    let live = router.live_snapshot();
    let costs = router.costs();
    let prices = RouterModelInfo {
        cost_map: &costs.map,
        resolution: &router.lookup.resolution(&costs.providers),
        hf: &router.hf,
        snapshot: &live,
        metadata: &RouterMetadata::Declared("openai".to_owned()),
    };
    router.model_info("mistral/x", None).unwrap();
    assert_eq!(live.metadata_caches.full.cache_info().currsize, 1);
    prices.clear_caches();
    assert_eq!(live.metadata_caches.full.cache_info().currsize, 0);
    router.store_live_cost(&JsonObject::new());
    assert!(!Arc::ptr_eq(&live, &router.live_snapshot()));
}

#[test]
fn follow_mismatched_combined() {
    let router = build(AZURE, MISTRAL);
    let raw = r#"{"openai/azure/x":{"litellm_provider":"anthropic","mode":"chat","cache_read_input_token_cost":1},
        "azure/x":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":7}}"#;
    swap(&router, raw);
    check_cache(&router, Some("openai"), 7);
    check_cache(&router, None, 7);
    assert_eq!(registered(&router, "custom")[CACHE], number(7));
}

#[test]
fn follow_canonical_alias() {
    let raw = r#"{"mistral/":{"litellm_provider":"openai","mode":"chat"},
        "cohere_chat/0":{"litellm_provider":"anthropic","mode":"chat"},
        "conversation":{"litellm_provider":"cohere_chat","mode":"chat"},
        "real":{"litellm_provider":"mistral","mode":"chat","aliases":["mistral/x"]}}"#;
    let router = build(AZURE, raw);
    let costs = router.costs();
    let source = &costs.snapshot.catalog;
    assert!(is_non_openai_azure_model("azure/x", source));
    assert_eq!((router.inferred)("azure/").as_deref(), Some("azure"));
    let catalog = &costs.providers.catalog;
    let target = catalog.metadata("cohere_chat/0").unwrap();
    assert_eq!(target.provider, "anthropic");
    let fields = &catalog.entries["cohere_chat/0"].fields;
    assert_eq!(fields.metadata.litellm_provider, "anthropic");
    assert_eq!(catalog.lookup["mistral/x"].as_ref(), "real");
    assert!(catalog.entries["mistral/"].fields.metadata.mode.is_some());
    assert_eq!(catalog.metadata("mistral/").unwrap().provider, "openai");
    assert_eq!(catalog.metadata("mistral/x").unwrap().model, "real");
    swap(&router, "{}");
    assert_eq!(group(&router, "service").unwrap().providers, ["openai"]);
}

#[test]
fn follow_replay_keeps_prefixes() {
    let entries = r#"[{"model_name":"first","litellm_params":{"model":"mistral/x"}},
        {"model_name":"service","litellm_params":{"model":"azure/x"},
         "model_info":{"id":"custom","input_cost_per_token":4}}]"#;
    let router = build(entries, MISTRAL);
    let raw = r#"{"mistral/x":{"litellm_provider":"cohere_chat","mode":"chat"},
        "azure/x":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":9}}"#;
    swap(&router, raw);
    assert_eq!(registered(&router, "custom")[CACHE], number(9));
    assert!(infers(&router, "cohere/mistral/x", "cohere_chat"));
}

const WILDCARD: &str = r#"[{"model_name":"openrouter/*","litellm_params":{"model":"openrouter/*"},
    "model_info":{"id":"wild"}}]"#;
const FRESH: &str = r#"{"openrouter/fresh":{"litellm_provider":"openrouter","mode":"chat",
    "input_cost_per_token":2}}"#;
const NIGHT: &str = r#"[{"model_name":"night","litellm_params":{"model":"openrouter/fresh"},
    "model_info":{"id":"night-id","off_peak_pricing":{"input_cost_per_token":1}}}]"#;

#[rstest]
#[case::bare("fresh", "fresh")]
#[case::aliased("gpt-4.1", "azure/gpt-41")]
fn follow_replay_order(#[case] name: &str, #[case] base: &str) {
    let source = NIGHT.trim_matches(['[', ']']);
    let priced = r#"{"model_name":"priced","litellm_params":{"model":"azure/other"},
        "model_info":{"id":"custom","base_model":"fresh","input_cost_per_token":4}}"#;
    let rates = r#"{"openrouter/fresh":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2},
        "fresh":{"litellm_provider":"vertex_ai-chat-models","mode":"chat","input_cost_per_token_priority":7}}"#;
    let source_row = source.replace("fresh", name);
    let consumer = priced.replace("fresh", base);
    let catalog = rates.replace("fresh", name);
    let later = build(&format!("[{source_row},{consumer}]"), "{}");
    swap(&later, &catalog);
    assert_eq!(price(&registered(&later, "night-id")), Decimal::from(2_u32));
    assert_eq!((later.inferred)(name).as_deref(), Some("openrouter"));
    let row = registered(&later, "custom");
    assert_eq!(price(&row), Decimal::from(4_u32));
    assert!(!row.contains_key(TIER));

    let earlier = build(&format!("[{consumer},{source_row}]"), "{}");
    swap(&earlier, &catalog);
    assert_eq!(registered(&earlier, "custom")[TIER], number(7));
}

#[test]
fn follow_inherited_id_collision() {
    let router = build(WILDCARD, FRESH);
    upsert(&router, NIGHT);
    let first = registered(&router, "night-id");
    let provider = Json::Text("openrouter".to_owned());
    assert_eq!(first["litellm_provider"], provider);
    let other = r#"[{"model_name":"other","litellm_params":{"model":"openai/other"},
        "model_info":{"id":"NIGHT-ID","litellm_provider":"openai"}}]"#;
    upsert(&router, other);
    let second = registered(&router, "night-id");
    assert_eq!(second["litellm_provider"], Json::Text("openai".to_owned()));
    fill_history(&router);
    let extra = r#"{"extra":{"litellm_provider":"anthropic","mode":"chat"}}"#;
    swap(&router, extra);
    routes_wild(&router, "fresh");
    assert!(router.costs().history[&Set::Openrouter].contains("night-id"));
    assert!(router.costs().history[&Set::OpenAiChatCompletion].contains("NIGHT-ID"));
    fill_history(&router);
    swap(&router, r#"{"next":{"litellm_provider":"openai"}}"#);
    routes_wild(&router, "fresh");
}

#[test]
fn follow_reactivated_history() {
    let bare = r#"{"fresh":{"litellm_provider":"openrouter","mode":"chat"}}"#;
    let router = build(WILDCARD, bare);
    swap(&router, FRESH);
    fill_history(&router);
    upsert(&router, NIGHT);
    let costs = router.costs();
    assert!(!costs.history.contains_key(&Set::Groq));
    assert!(costs.history[&Set::Openrouter].contains("fresh"));
    routes_wild(&router, "fresh");
}

#[test]
fn follow_alias_provider() {
    let entries = AZURE.replace("azure/x", "azure/y");
    let router = build(&entries, COHERE);
    let raw = r#"{"x":{"litellm_provider":"groq","mode":"chat","aliases":["y"]},
        "azure/y":{"litellm_provider":"azure","mode":"chat","cache_read_input_token_cost":6}}"#;
    swap(&router, raw);
    assert_eq!((router.inferred)("x").as_deref(), Some("cohere_chat"));
    assert!(infers(&router, "cohere/x", "cohere_chat"));
    assert_eq!((router.inferred)("cohere/y").as_deref(), Some("cohere"));
    assert_eq!(group(&router, "service").unwrap().providers, ["azure"]);
    assert_eq!(registered(&router, "custom")[CACHE], number(6));
    let azure = router.model_info("azure/y", None).unwrap();
    assert_eq!(azure[CACHE], number(6));
}

#[test]
fn follow_alias_routes() {
    let raw = r#"{"openrouter/fresh":{"litellm_provider":"openrouter","mode":"chat","aliases":["new-alias","taken"]},
        "taken":{"litellm_provider":"anthropic","mode":"chat"},
        "video":{"litellm_provider":"vertex_ai-video-models","aliases":["vertex_ai/clip"]}}"#;
    let router = build(WILDCARD, raw);
    routes_wild(&router, "new-alias");
    assert!(!router.costs().history[&Set::Openrouter].contains("taken"));
    swap(&router, "{}");
    routes_wild(&router, "new-alias");
    assert_eq!((router.inferred)("clip").as_deref(), Some("vertex_ai"));
    assert_eq!((router.inferred)("taken").as_deref(), Some("anthropic"));
}

#[test]
fn follow_overlap_token_limits() {
    let router = Arc::new(build(AZURE, MISTRAL));
    let active = router.catalog_snapshot();
    let spec = &active.models[active.id_index["custom"]];
    let raw = r#"{"mistral/x":{"litellm_provider":"cohere_chat","mode":"chat"},
        "azure/x":{"litellm_provider":"openai","mode":"chat","max_input_tokens":11},
        "openai/azure/x":{"litellm_provider":"openai","mode":"chat","max_input_tokens":22}}"#;
    swap(&router, raw);
    let limits = RouterTokenLimits {
        source: Arc::new(Arc::clone(&router)),
    };
    assert_eq!(limits.max_input_tokens(spec, "service"), Some(22));
    let mut supplied = spec.clone();
    let base = Json::Text("azure/other".to_owned());
    supplied.model_info.insert("base_model".to_owned(), base);
    assert_eq!(limits.max_input_tokens(&supplied, "service"), Some(22));
    let service = group(&router, "service").unwrap();
    assert_eq!(service.providers, ["openai"]);
    assert_eq!(service.max_input_tokens, Some(Decimal::from(11_u32)));
    let info = router.model_info("azure/x", None).unwrap();
    assert_eq!(info["max_input_tokens"], number(11));
}

#[test]
fn follow_zero_overrides() {
    let entries = r#"[{"model_name":"service","litellm_params":{"model":"azure/x"},
        "model_info":{"id":"custom","input_cost_per_token":0,"cache_read_input_token_cost":0,
            "input_cost_per_token_priority":0,"off_peak_pricing":{"input_cost_per_token":1}}}]"#;
    let router = build(entries, MISTRAL);
    let raw = r#"{"azure/x":{"litellm_provider":"openai","mode":"chat","input_cost_per_token":7,
            "cache_read_input_token_cost":2,"cache_creation_input_token_cost":3,"input_cost_per_token_priority":8}}"#;
    swap(&router, raw);
    let row = registered(&router, "custom");
    assert_eq!(price(&row), Decimal::ZERO);
    assert_eq!(row[CACHE], number(0));
    assert_eq!(row[TIER], number(0));
    assert_eq!(row["cache_creation_input_token_cost"], number(3));
    assert!(!row.contains_key("litellm_provider"));
}

#[test]
fn follow_registration_spelling() {
    let router = build(AZURE, MISTRAL);
    let raw = r#"{"azure/X":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":2}}"#;
    swap(&router, raw);
    let costs = router.costs();
    assert!(!costs.map.entries.contains_key("azure/x"));
    assert!(costs.map.entries.contains_key("azure/X"));
    assert_eq!(registered(&router, "custom")[CACHE], number(2));
    check_cache(&router, None, 2);
}

const ZEBRA: &str = r#"{"openrouter/zebra":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2}}"#;
const CASED: &str = r#"{"openrouter/Zebra":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2}}"#;

const BOTH: &str = r#"{"openrouter/zebra":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2},
    "zebra":{"litellm_provider":"openrouter","mode":"chat"}}"#;

fn remove_zebra(router: &ProxyRouter) {
    let removed = r#"[{"model_name":"removed","litellm_params":{"model":"openrouter/zebra"},
            "model_info":{"id":"openrouter/zebra","litellm_provider":"openrouter","input_cost_per_token":2}}]"#;
    upsert(router, removed);
    let mut held = router.catalog.write().unwrap();
    let catalog = Arc::make_mut(&mut held);
    catalog.remove("openrouter/zebra", 1).unwrap();
}

fn fill_registry(router: &ProxyRouter, set: Set, count: usize, catalog: &str, known_id: bool) {
    swap(router, catalog);
    let deleted = catalog == "{}";
    if deleted {
        remove_zebra(router);
    }
    let mut registry = router.registry.try_lock().unwrap();
    if deleted {
        assert!(registry.provider_sets.models_by_provider["openrouter"].contains("zebra"));
        assert!(!registry.provider_sets.sets.contains_key(&Set::Openrouter));
    }
    let mut names: Vec<String> = (0..count).map(|index| format!("a-{index}")).collect();
    if known_id {
        names.push("night-id".to_owned());
    }
    let row: Json = serde_json::from_str(r#"{"litellm_provider":"openrouter"}"#).unwrap();
    for name in names.iter().filter(|_| deleted) {
        registry.model_cost.insert(name.clone(), row.clone());
    }
    let sets = &mut registry.provider_sets.sets;
    sets.entry(set).or_default().extend(names);
    router.refresh_cost_map(&registry).unwrap();
    if known_id {
        let current = registry.provider_sets.sets.get_mut(&set).unwrap();
        current.insert("a-extra".to_owned());
        registry.model_cost.insert("a-extra".to_owned(), row);
        assert!(router.costs().history[&set].contains("night-id"));
    }
}

// Inactive filler names can also keep the OpenRouter cost rows their deleted deployments registered.
#[rstest]
#[case::historical(ZEBRA, Set::OpenAiChatCompletion, 19_998, false, "night-id")]
#[case::active(BOTH, Set::OpenAiChatCompletion, 19_999, false, "night-id")]
#[case::different_spelling(&BOTH.replacen("zebra", "Zebra", 1), Set::OpenAiChatCompletion, 19_998, false, "night-id")]
#[case::openrouter(ZEBRA, Set::Openrouter, 19_998, false, "night-id")]
#[case::cased_openrouter(CASED, Set::Openrouter, 19_998, false, "night-id")]
#[case::inactive_rows("{}", Set::Openrouter, 19_999, false, "night-id")]
#[case::inactive_id("{}", Set::Openrouter, 19_998, true, "night-id")]
#[case::chatgpt("{}", Set::Openrouter, 19_999, false, "chatgpt/night-id")]
#[case::copilot("{}", Set::Openrouter, 19_999, false, "github_copilot/night-id")]
fn follow_full_registry(
    #[case] catalog: &str,
    #[case] set: Set,
    #[case] filler: usize,
    #[case] known_id: bool,
    #[case] id: &str,
) {
    let learned = r#"{"zebra":{"litellm_provider":"openrouter","mode":"chat"}}"#;
    let router = build(WILDCARD, learned);
    fill_registry(&router, set, filler, catalog, known_id);
    assert_eq!(total(&router), 20_000);
    if catalog == "{}" {
        routes_wild(&router, "zebra");
        assert!(router.costs().history[&set].contains("zebra"));
    }
    let night = NIGHT.replace("fresh", "zebra").replace("night-id", id);
    upsert(&router, &night);
    assert_eq!(total(&router), 20_000);
    let active = &router.costs().history[&Set::Openrouter];
    assert!(active.contains("zebra"));
    assert!(active.contains("night-id"));
    let check_routes = || {
        routes_wild(&router, "zebra");
        if id != "night-id" {
            routes_wild(&router, "night-id");
        }
    };
    check_routes();
    swap(&router, "{}");
    check_routes();
}

#[rstest]
#[case::reasoning("reasoning_effort")]
#[case::web_search("web_search_options")]
fn follow_hosted_capabilities(#[case] name: &str) {
    let entries = r#"[{"model_name":"hosted","litellm_params":{"model":"perplexity/capable-model"},
            "model_info":{"id":"perplexity/capable-model"}}]"#;
    let original = r#"{"perplexity/capable-model":{"litellm_provider":"cohere_chat"}}"#;
    let router = build(entries, original);
    let capable = r#"{"perplexity/capable-model":{"litellm_provider":"perplexity","mode":"chat",
        "supports_reasoning":true,"supports_web_search":true}}"#;
    let plain = r#"{"perplexity/capable-model":{"litellm_provider":"perplexity","mode":"chat"}}"#;
    let parameter = Json::Text(name.to_owned());
    let supported = || listed(&router, "perplexity/capable-model", None).contains(&parameter);
    swap(&router, capable);
    assert!(supported());
    let before = group(&router, "hosted").unwrap();
    let advertised = before.supported_openai_params.unwrap();
    assert!(advertised.iter().any(|param| param == name));
    let prefixed = "cohere/perplexity/capable-model";
    assert!(infers(&router, prefixed, "cohere_chat"));
    swap(&router, plain);
    assert!(!supported());
    let after = group(&router, "hosted").unwrap();
    let updated = after.supported_openai_params.unwrap();
    assert!(!updated.iter().any(|param| param == name));
}

#[test]
fn follow_prunes_aliased_tier() {
    let entries = r#"[{"model_name":"service","litellm_params":{"model":"azure/deploy"},
            "model_info":{"id":"custom","base_model":"ada","input_cost_per_token":4}}]"#;
    let router = build(entries, &MISTRAL.replace("/x", "/ada"));
    fill_history(&router);
    let raw = r#"{"azure/ada":{"litellm_provider":"openai","mode":"chat","input_cost_per_token_priority":7}}"#;
    swap(&router, raw);
    assert_eq!(registered(&router, "custom")[TIER], number(7));
    assert_eq!((router.inferred)("azure/ada").as_deref(), Some("openai"));
    assert!(!router.cost_map_snapshot().entries.contains_key("ada"));
}

#[test]
fn follow_bounded_alias_provider() {
    let at_limit = "x".repeat(32);
    let over = "y".repeat(33);
    let raw = format!(
        r#"{{"small":{{"litellm_provider":"{at_limit}","aliases":["short"]}},
        "large":{{"litellm_provider":"{over}","aliases":["long"]}}}}"#
    );
    let router = build("[]", &raw);
    let costs = router.costs();
    assert!(costs.providers.catalog.entries.contains_key("short"));
    assert!(!costs.providers.catalog.entries.contains_key("long"));
    let long = costs.providers.catalog.metadata("long").unwrap();
    assert_eq!(long.provider, over);
}

fn listed(router: &ProxyRouter, name: &str, provider: Option<&str>) -> Vec<Json> {
    let mut info = router.model_info(name, provider).unwrap();
    let Some(Json::List(params)) = info.shift_remove("supported_openai_params") else {
        panic!("expected OpenAI parameters");
    };
    params
}

const OPENAI_TEXT: &str = "text-completion-openai";
const GPT: &str = "top_p tool_choice audio user";
const STUDIO_AUDIO: &str = "top_p audio user audio";
const STUDIO: &str = "top_p audio user";
const AUDIO: &str = "top_p tool_choice audio user audio";
const SERIES: &str = "audio user reasoning_effort";
const TEXT: &str = "top_p user tool_choice";
const UNKNOWN: &str = "top_p tool_choice audio";

fn check_list(mut params: Vec<Json>, expected: &str) {
    let markers = ["top_p", "audio", "user", "reasoning_effort", "tool_choice"];
    let last_audio = params.last() == Some(&Json::Text("audio".to_owned()));
    assert_eq!(last_audio, expected.ends_with("user audio"));
    params.retain(|key| matches!(key, Json::Text(text) if markers.contains(&text.as_str())));
    let keys = expected.split(' ').map(|key| Json::Text(key.to_owned()));
    assert_eq!(params, keys.collect::<Vec<_>>());
}

#[rstest]
#[case::openai("openai", "retained-demo", "openai", "", GPT)] // utils.py:8461
#[case::openai_tuned("openai", "ft:demo", "openai", "", GPT)] // gpt_transformation.py:181
#[case::openai_audio("openai", "demo-audio", "openai", "", GPT)] // utils.py:8731-8736
#[case::openai_series("openai", "o3-demo-audio", "openai", "", SERIES)] // utils.py:8731
#[case::studio("azure_ai", "demo", "openai", "", STUDIO)] // azure_ai/chat/transformation.py:77
#[case::studio_tuned("azure_ai", "ft:demo", "openai", "", STUDIO)] // gpt_transformation.py:181
#[case::studio_audio("azure_ai", "demo-audio", "openai", "", STUDIO_AUDIO)] // openai.py:197
#[case::prefix_only("azure_ai", "azure_ai/o3-audio", "openai", "", STUDIO_AUDIO)] // o_series_transformation.py:118
#[case::studio_series("azure_ai", "o3-demo-audio", "openai", "", SERIES)] // openai.py:193
#[case::ragflow("ragflow", "demo", "openai", "", GPT)] // ragflow/chat/transformation.py:22
#[case::ragflow_tuned("ragflow", "ft:demo", "openai", "", GPT)] // gpt_transformation.py:181
#[case::ragflow_audio("ragflow", "demo-audio", "openai", "", AUDIO)] // gpt_audio_transformation.py:31
#[case::ragflow_series("ragflow", "o3-demo-audio", "openai", "", SERIES)] // o_series_transformation.py:52
#[case::text(OPENAI_TEXT, "demo", "openai", OPENAI_TEXT, TEXT)] // utils.py:8501
#[case::text_tuned(OPENAI_TEXT, "ft:demo", "openai", OPENAI_TEXT, TEXT)] // openai/completion/transformation.py:121
#[case::text_audio(OPENAI_TEXT, "demo-audio", "openai", "", TEXT)] // utils.py:8502
#[case::text_series(OPENAI_TEXT, "o3-demo-audio", "openai", "", TEXT)] // utils.py:8502
#[case::tenant("ragflow/tenant", "ft:demo-audio", "openai", "", AUDIO)] // get_supported_openai_params.py:48
#[case::tuned_audio("azure_ai", "ft:demo-audio", "openai", "", STUDIO_AUDIO)] // openai.py:197
#[case::reasoning("ragflow", "ft:gpt-5-audio", "openai", "", "user reasoning_effort")] // openai.py:195
#[case::claude("azure_ai", "ft:claude-audio", "openai", "", "top_p tool_choice user")] // azure_ai/common_utils.py:334
#[case::ragflow_text("ragflow", "ft:demo-audio", OPENAI_TEXT, "", GPT)] // gpt_audio_transformation.py:34
#[case::studio_text("azure_ai", "ft:demo-audio", OPENAI_TEXT, "", STUDIO)] // gpt_audio_transformation.py:34
#[case::together_ai("together_ai", "retained-demo", "", "", GPT)] // together_ai/chat/transformation.py:217
#[case::fine_tune("together_ai", "ft:demo", "openai", "", GPT)] // utils.py:3429
#[case::fine_tune_row("together_ai", "ft:demo", "openai", "openai", GPT)] // utils.py:3429
#[case::fine_tune_other("together_ai", "ft:demo", "openai", "anthropic", GPT)] // utils.py:3429
#[case::price_only("together_ai", "ft:demo", "", "openai", UNKNOWN)] // __init__.py:753
#[case::multi_colon("together_ai", "ft:demo:org", "", "openai", GPT)] // __init__.py:753
#[case::never_openai("together_ai", "other-demo", "", "", UNKNOWN)] // gpt_transformation.py:181
#[case::openai_reasoning("openai", "ft:gpt-5-audio", "openai", "", "user reasoning_effort")]
fn follow_known_openai_params(
    #[case] host: &str,
    #[case] name: &str,
    #[case] member: &str,
    #[case] bare: &str,
    #[case] expected: &str,
) {
    let route = if host == "ragflow" { "chat/id/" } else { "" };
    let key = format!("{host}/{route}{name}");
    let row = |id: &str, provider: &str| {
        format!(r#""{id}":{{"litellm_provider":"{provider}","mode":"chat"}}"#)
    };
    let entry = format!(
        r#"[{{"model_name":"tuned","litellm_params":{{"model":"openai/x"}},
        "model_info":{{"id":"{name}","litellm_provider":"{member}"}}}}]"#
    );
    let entries = if member.is_empty() { "[]" } else { &entry };
    let initial = row("retained-demo", "openai");
    let learned = row(&key, member);
    let prior = if member.is_empty() { initial } else { learned };
    let router = build(entries, &format!("{{{prior}}}"));
    let mut rows = vec![row(&key, host)];
    if !route.is_empty() {
        rows.push(row(&format!("{host}/{name}"), host));
    }
    if !bare.is_empty() {
        rows.push(row(name, bare));
    }
    swap(&router, &format!("{{{}}}", rows.join(",")));
    let chat = member != OPENAI_TEXT && expected != UNKNOWN && !name.contains('/');
    assert_eq!(infers(&router, name, "openai"), chat);
    check_list(listed(&router, name, Some(host)), expected);
    if !member.is_empty() && !host.contains('/') {
        assert!(infers(&router, &key, host));
        check_list(listed(&router, &key, None), expected);
    }
}

#[rstest]
#[case::ordinary("demo")]
#[case::registered("ft:demo")]
fn follow_text_target(#[case] name: &str) {
    let entries = r#"[{"model_name":"tuned","litellm_params":{"model":"openai/x"},
        "model_info":{"id":"ft:demo","litellm_provider":"openai"}}]"#;
    let router = build(entries, r#"{"demo":{"litellm_provider":"openai"}}"#);
    let text = format!(r#"{{"{name}":{{"litellm_provider":"{OPENAI_TEXT}"}}}}"#);
    swap(&router, &text);
    let costs = router.costs();
    assert!(infers(&router, name, "openai"));
    assert!(costs.openai.chat_models.contains(name));
    assert!(costs.openai.text_models.contains(name));
    let target = costs.providers.catalog.metadata(name).unwrap();
    assert_eq!(target.provider, OPENAI_TEXT);
}

#[test]
fn follow_hosted_base_model() {
    let entries = r#"[{"model_name":"hosted","litellm_params":{"model":"perplexity/demo","base_model":"azure/x"},
        "model_info":{"id":"custom","input_cost_per_token":4}}]"#;
    let router = build(entries, MISTRAL);
    let raw = r#"{"perplexity/demo":{"litellm_provider":"perplexity","mode":"chat","cache_read_input_token_cost":6},
        "azure/x":{"litellm_provider":"openai","mode":"chat","input_cost_per_token_priority":7}}"#;
    swap(&router, raw);
    let row = registered(&router, "custom");
    assert_eq!(price(&row), Decimal::from(4_u32));
    assert_eq!(row[CACHE], number(6));
    assert_eq!(row[TIER], number(7));
}

#[test]
fn follow_cohere_target() {
    let entries = r#"[{"model_name":"other","litellm_params":{"model":"openai/other"},
            "model_info":{"id":"cohere_chat/0","off_peak_pricing":{"input_cost_per_token":1}}},
        {"model_name":"service","litellm_params":{"model":"azure/x"},
            "model_info":{"id":"custom","input_cost_per_token":4}}]"#;
    let router = build(entries, COHERE);
    let raw = r#"{"openai/other":{"litellm_provider":"openai","mode":"chat","input_cost_per_token":2},
        "azure/x":{"litellm_provider":"openai","mode":"chat","cache_read_input_token_cost":9}}"#;
    swap(&router, raw);
    let first = registered(&router, "cohere_chat/0");
    assert_eq!(first["litellm_provider"], Json::Text("openai".to_owned()));
    assert_eq!(registered(&router, "custom")[CACHE], number(9));
    let catalog = &router.costs().providers.catalog;
    assert_eq!(catalog.lookup["x"].as_ref(), "cohere_chat/1");
}

#[rstest]
#[case::fallback("ft:demo+1")]
#[case::replicate("ft:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")]
fn follow_registered_fine_tune(#[case] name: &str) {
    let rows = r#"[{"model_name":"night","litellm_params":{"model":"vendor/fresh"},
        "model_info":{"id":"ft:demo+1","input_cost_per_token_priority":7,
        "off_peak_pricing":{"input_cost_per_token":1}}},
        {"model_name":"priced","litellm_params":{"model":"azure/other"},
        "model_info":{"id":"custom","base_model":"ft:demo+1","input_cost_per_token":4}}]"#;
    let raw = r#"{"vendor/fresh":{"litellm_provider":"openai","mode":"chat","input_cost_per_token":2},
        "fallback_generalizations":{"rules":[{"pattern":"^ft:","model_info":{"litellm_provider":"anthropic"}}]}}"#;
    let entries = rows.replace("ft:demo+1", name);
    let router = build(&entries, &raw.replace("openai", "anthropic"));
    swap(&router, raw);
    assert_eq!(registered(&router, "custom")[TIER], number(7));
    assert!(infers(&router, name, "openai"));
    assert!(!infers(&router, &name.to_uppercase(), "openai"));
}

#[test]
fn follow_retry_membership() {
    let entries = r#"[{"model_name":"priced","litellm_params":{"model":"azure/other"},
            "model_info":{"id":"custom","base_model":"fresh","input_cost_per_token":4}},
        {"model_name":"waiting","litellm_params":{"model":"vendor/fresh"},
            "model_info":{"id":"waiting-id","off_peak_pricing":{"input_cost_per_token":1}}}]"#;
    let router = build(entries, "{}");
    let raw = r#"{"vendor/fresh":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2},
        "fresh":{"litellm_provider":"vertex_ai-chat-models","mode":"chat","input_cost_per_token_priority":7}}"#;
    swap(&router, raw);
    assert!(router.catalog_snapshot().provider_unresolved.is_empty());
    let waiting = registered(&router, "waiting-id");
    assert_eq!(price(&waiting), Decimal::from(2_u32));
    assert_eq!((router.inferred)("fresh").as_deref(), Some("openrouter"));
    let row = registered(&router, "custom");
    assert_eq!(price(&row), Decimal::from(4_u32));
    assert!(!row.contains_key(TIER));
}

const SOURCE: &str = r#"{"vendor/fresh":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2},
    "openrouter/fresh":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":3}}"#;

// Bare fresh inherits a price under Fresh but not one under openrouter/fresh.
const FRESH_CHAIN: &str = r#"{"vendor/fresh":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2},
    "Fresh":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":3}}"#;

// One swap retries each waiting deployment once, in order, over what the attempts before it registered.
#[rstest]
#[case::source_first(&[0, 1], SOURCE, &[])]
#[case::bare_first(&[1, 0], SOURCE, &["bare"])]
#[case::priced_chain(&[0, 2, 3], SOURCE, &["tail"])]
#[case::own_registration(&[2], r#"{"Fresh":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":3}}"#, &[])]
#[case::fine_tune(&[4, 5], r#"{"vendor/fresh":{"litellm_provider":"openai","mode":"chat","input_cost_per_token":2}}"#, &[])]
#[case::fresh_chain(&[0, 2, 3], FRESH_CHAIN, &[])]
fn follow_retry_order(#[case] order: &[usize], #[case] raw: &str, #[case] waiting: &[&str]) {
    let rows = [
        r#"{"model_name":"night","litellm_params":{"model":"vendor/fresh"},
        "model_info":{"id":"night-id","off_peak_pricing":{"input_cost_per_token":1}}}"#,
        r#"{"model_name":"bare","litellm_params":{"model":"fresh"}}"#,
        r#"{"model_name":"priced","litellm_params":{"model":"fresh"},
        "model_info":{"id":"tail","off_peak_pricing":{"input_cost_per_token":1}}}"#,
        r#"{"model_name":"tail","litellm_params":{"model":"tail"}}"#,
        r#"{"model_name":"night","litellm_params":{"model":"vendor/fresh"},
        "model_info":{"id":"ft:demo","off_peak_pricing":{"input_cost_per_token":1}}}"#,
        r#"{"model_name":"tuned","litellm_params":{"model":"ft:demo"}}"#,
    ];
    let chosen: Vec<&str> = order.iter().map(|index| rows[*index]).collect();
    let router = build(&format!("[{}]", chosen.join(",")), "{}");
    let built = router.catalog_snapshot();
    assert_eq!(built.provider_unresolved.len(), order.len());
    swap(&router, raw);
    let catalog = router.catalog_snapshot();
    let unresolved = catalog.provider_unresolved.iter();
    let names: Vec<&str> = unresolved.map(|input| input.model_name.as_str()).collect();
    assert_eq!(names, waiting);
    let admitted = order.len().saturating_sub(waiting.len());
    assert_eq!(catalog.models.len(), admitted);
}

#[test]
fn follow_waiting_base_model() {
    let entries = r#"[{"model_name":"service","litellm_params":{"model":"vendor/deploy"},
            "model_info":{"id":"custom","base_model":"fresh","input_cost_per_token":4}},
        {"model_name":"tier","litellm_params":{"model":"vendor/other","base_model":"azure/x"},
            "model_info":{"id":"priced","input_cost_per_token":4}}]"#;
    let learned = r#"{"fresh":{"litellm_provider":"openrouter","mode":"chat"},
        "mistral/x":{"litellm_provider":"mistral","mode":"chat"}}"#;
    let router = build(entries, learned);
    assert_eq!(router.catalog_snapshot().provider_unresolved.len(), 2);
    fill_history(&router);
    let raw = r#"{"vendor/deploy":{"litellm_provider":"openrouter","mode":"chat"},
        "vendor/other":{"litellm_provider":"openrouter","mode":"chat"},
        "fresh":{"litellm_provider":"vertex_ai-chat-models","mode":"chat","input_cost_per_token_priority":7},
        "azure/x":{"litellm_provider":"openai","mode":"chat","input_cost_per_token_priority":7}}"#;
    swap(&router, raw);
    assert!(router.catalog_snapshot().provider_unresolved.is_empty());
    assert!(infers(&router, "fresh", "openrouter"));
    let row = registered(&router, "custom");
    assert_eq!(price(&row), Decimal::from(4_u32));
    // Re-registering the admitted ID seeds missing price fields from the projected metadata.
    assert_eq!(row[TIER], Json::Null);
    assert_eq!(registered(&router, "priced")[TIER], number(7));
    swap(&router, raw);
    assert_eq!(registered(&router, "priced")[TIER], number(7));
}

#[test]
fn follow_replay_params() {
    let plain = deployment(AZURE).litellm_params;
    let (borrowed, undeclared) = pricing_input(&plain, None);
    assert!(matches!(borrowed, Cow::Borrowed(original) if addr_eq(original, &raw const plain)));
    assert!(matches!(undeclared, RouterMetadata::CostMapOnly));
    let mut params = plain.clone();
    let provider = Json::Text("azure".to_owned());
    params.insert("custom_llm_provider".to_owned(), provider);
    let (owned, declared) = pricing_input(&params, Some("azure"));
    assert!(matches!(owned, Cow::Owned(pricing) if pricing == plain));
    assert!(params.contains_key("custom_llm_provider"));
    assert!(matches!(declared, RouterMetadata::Declared(name) if name == "azure"));
}
