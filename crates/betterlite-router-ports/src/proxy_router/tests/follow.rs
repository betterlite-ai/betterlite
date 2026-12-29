use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Barrier};
use std::thread;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_model_sets::{ProviderModelSet, ProviderModelSets};
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot as Deployments;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router::model_group_info::sources::GroupSources;
use betterlite_router::static_eligibility::tokens::TokenLimits as _;
use futures_util::FutureExt as _;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;

use super::load_config;
use crate::proxy_router::follow;
use crate::proxy_router::model_info::{
    InstalledRouter, RouterMetadata, RouterModelInfoLookup as _,
};
use crate::proxy_router::parameters::{GroupProviders, alias_catalog};
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::pre_call_inputs::RouterTokenLimits;
use crate::proxy_router::router::ProxyRouter;

const PAID: &str = r#"[
    {"model_name":"paid","litellm_params":{"model":"gpt-4o"},"model_info":{"id":"paid-id","input_cost_per_token":4}},
    {"model_name":"strategy","litellm_params":{"model":"gpt-4o"},"model_info":{"id":"strategy-id","input_cost_per_token":5}}
]"#;
const PRICE: &str = "input_cost_per_token";
const UPDATED: &str = r#"{
    "gpt-4o":{"litellm_provider":"openai","mode":"chat","input_cost_per_token":7,"cache_read_input_token_cost":2},
    "new-backend":{"litellm_provider":"anthropic","mode":"chat","supports_fast_mode":true,"max_input_tokens":512}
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
    let installed = InstalledRouter::new(router);
    let catalog = Deployments {
        catalog: &installed.snapshot,
    };
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&installed.snapshot, &indexes);
    let metadata = installed.metadata(&catalog);
    let resolution = metadata.resolution;
    let costs = &installed.costs;
    let sources = GroupSources {
        deployment_info: &metadata,
        providers: &GroupProviders {
            resolution,
            costs,
            inferred: &router.inferred,
        },
        parameters: &ChatParams {
            resolution,
            cost_map: &costs.map,
        },
        cost_map: &costs.map,
        fast_mode_catalog: &costs.fast_mode,
    };
    let Some(Ok(info)) = queries
        .cached_model_group_info(&sources, name, &mut ModelCostKeys::default())
        .now_or_never()
    else {
        panic!("group metadata did not resolve synchronously");
    };
    info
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
    let mut initial = router.registry.lock().unwrap();
    initial.keys.generation = 12;
    initial.keys.lowercase_index = Some(HashMap::new());
    drop(initial);
    swap(&router, UPDATED);
    let after = router.model_info("gpt-4o", None).unwrap();
    assert_eq!(price(&after), Decimal::from(7_u32));
    let replacement = router.cost_map_snapshot();
    assert!(!replacement.entries.contains_key("gpt-4o-mini"));
    assert!(old.entries.contains_key("gpt-4o-mini"));
    let registry = router.registry.lock().unwrap();
    assert_eq!(registry.keys.generation, 0);
    assert!(registry.keys.lowercase_index.is_none());
    assert!(registry.provider_sets.sets[&ProviderModelSet::Anthropic].contains("new-backend"));
    let chat = &registry.provider_sets.sets[&ProviderModelSet::OpenAiChatCompletion];
    assert!(chat.contains("gpt-4o-mini"));
}

#[test]
fn follow_reapplies_the_deployment_price_with_the_new_cache_rate() {
    let router = ProxyRouter::build(parts(PAID)).unwrap();
    let mut catalog = router.catalog.write().unwrap();
    let strategy = &mut Arc::make_mut(&mut catalog).models[1].litellm_params;
    strategy.insert(
        "model".to_owned(),
        Json::Text("auto_router/complexity_router".to_owned()),
    );
    drop(catalog);
    swap(&router, UPDATED);
    let paid = group(&router, "paid").unwrap();
    assert_eq!(paid.input_cost_per_token, Some(Decimal::from(4_u32)));
    let backend = router.model_info("gpt-4o", None).unwrap();
    assert_eq!(price(&backend), Decimal::from(7_u32));
    let registry = router.registry.lock().unwrap();
    let Json::Object(row) = &registry.model_cost["paid-id"] else {
        panic!("the deployment price was lost");
    };
    assert_eq!(price(row), Decimal::from(4_u32));
    let cached = &row["cache_read_input_token_cost"];
    assert_eq!(cached, &Json::Number(Number::from(2_u64)));
    let Json::Object(stripped) = &registry.model_cost["strategy-id"] else {
        panic!("the strategy registration was lost");
    };
    assert!(!stripped.contains_key(PRICE));
    assert!(registry.runtime_registered.is_empty());
}

#[test]
fn follow_recomputes_cached_group_info_and_fast_mode() {
    let initial = snapshot(
        r#"{"new-backend":{"litellm_provider":"anthropic","mode":"chat","input_cost_per_token":3}}"#,
    );
    let store = Arc::new(CatalogStore::from(initial));
    let configured = parts(r#"[{"model_name":"fast","litellm_params":{"model":"new-backend"}}]"#);
    let router =
        ProxyRouter::build_over(configured, Arc::clone(&store), RouterMetadata::CostMapOnly)
            .unwrap();
    assert!(Arc::ptr_eq(&router.lookup.model_cost, &store));
    let before = group(&router, "fast").unwrap();
    assert_eq!(before.input_cost_per_token, Some(Decimal::from(3_u32)));
    assert!(!before.supports_fast_mode);
    swap(&router, UPDATED);
    assert!(group(&router, "fast").unwrap().supports_fast_mode);
}

#[test]
fn follow_retries_unresolved_config_until_the_provider_is_known() {
    let configured = parts(
        r#"[{"model_name":"waiting","litellm_params":{"model":"new-backend"},"model_info":{"id":"waiting-id"}}]"#,
    );
    let router = Arc::new(
        ProxyRouter::build_over(configured, Arc::default(), RouterMetadata::CostMapOnly).unwrap(),
    );
    assert!(group(&router, "waiting").is_none());
    swap(&router, "{}");
    assert_eq!(router.catalog_snapshot().provider_unresolved.len(), 1);
    assert!(group(&router, "waiting").is_none());
    swap(&router, UPDATED);
    let active = router.catalog_snapshot();
    assert!(active.provider_unresolved.is_empty());
    assert_eq!(active.id_index.get("waiting-id"), Some(&0));
    assert_eq!(group(&router, "waiting").unwrap().providers, ["anthropic"]);
    let limits = RouterTokenLimits {
        source: Arc::new(Arc::clone(&router)),
    };
    let window = limits.max_input_tokens(&active.models[0], "waiting");
    assert_eq!(window, Some(512));
    swap(&router, "{}");
    assert_eq!(router.catalog_snapshot().models.len(), 1);
    let retained = group(&router, "waiting").unwrap();
    assert_eq!(retained.providers, ["anthropic"]);
    assert!(!retained.supports_fast_mode);
}

fn candidates(router: &ProxyRouter, name: &str) -> BTreeSet<String> {
    router
        .catalog_queries(&router.catalog_snapshot(), &router.indexes_snapshot())
        .lookup
        .candidate_model_ids(name, None)
        .unwrap()
}

#[test]
fn follow_admitted_name_shadows_the_routing_group() {
    let mut configured = parts(
        r#"[
        {"model_name":"chat","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"member"}},
        {"model_name":"cheap","litellm_params":{"model":"new-backend"},"model_info":{"id":"direct"}}
    ]"#,
    );
    configured.routing_groups = load_config().sections.routing_groups;
    let router = ProxyRouter::build(configured).unwrap();
    let members = BTreeSet::from(["member".to_owned()]);
    assert_eq!(candidates(&router, "cheap"), members);
    swap(&router, UPDATED);
    let direct = BTreeSet::from(["direct".to_owned()]);
    assert_eq!(candidates(&router, "cheap"), direct);
    assert!(candidates(&router, "chat-alias").contains("member"));
}

#[test]
fn follow_preserves_provider_wildcards_without_old_prices() {
    let configured = parts(
        r#"[
        {"model_name":"openai/*","litellm_params":{"model":"openai/*"},"model_info":{"id":"chat"}},
        {"model_name":"text-completion-openai/*","litellm_params":{"model":"text-completion-openai/*"},"model_info":{"id":"text"}}
    ]"#,
    );
    let router =
        ProxyRouter::build_over(configured, Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    let learned = r#"{
        "learned":{"litellm_provider":"openai","mode":"chat","input_cost_per_token":7},
        "legacy":{"litellm_provider":"text-completion-openai","mode":"completion","input_cost_per_token":1}
    }"#;
    swap(&router, learned);
    let chat = candidates(&router, "learned");
    let legacy = candidates(&router, "legacy");
    assert_eq!(chat, BTreeSet::from(["chat".to_owned()]));
    assert_eq!(legacy, BTreeSet::from(["text".to_owned()]));
    let priced = router.cost_map_snapshot();
    assert!(priced.entries.contains_key("legacy"));
    assert!(priced.entries.contains_key("learned"));

    swap(&router, "{}");
    assert_eq!(candidates(&router, "learned"), chat);
    assert_eq!(candidates(&router, "legacy"), legacy);
    let costs = router.cost_map_snapshot();
    assert!(!costs.entries.contains_key("legacy"));
    assert!(!costs.entries.contains_key("learned"));
    swap(
        &router,
        r#"{"legacy":{"litellm_provider":"anthropic","mode":"chat"}}"#,
    );
    assert_eq!(candidates(&router, "legacy"), legacy);
}

#[test]
fn follow_keeps_prefixed_provider_metadata_without_old_prices() {
    let deployments = parts(
        r#"[
        {"model_name":"command","litellm_params":{"model":"cohere/command-r-08-2024"}},
        {"model_name":"azure-chat","litellm_params":{"model":"azure/retained-mistral"}}
    ]"#,
    );
    let router =
        ProxyRouter::build_over(deployments, Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    let learned = r#"{
        "command-r-08-2024":{"litellm_provider":"cohere_chat","mode":"chat","input_cost_per_token":7},
        "mistral/retained-mistral":{"litellm_provider":"mistral","mode":"chat","input_cost_per_token":1}
    }"#;
    swap(&router, learned);
    assert_eq!(
        group(&router, "command").unwrap().providers,
        ["cohere_chat"]
    );
    assert_eq!(group(&router, "azure-chat").unwrap().providers, ["openai"]);
    swap(&router, "{}");
    assert_eq!(
        group(&router, "command").unwrap().providers,
        ["cohere_chat"]
    );
    assert_eq!(group(&router, "azure-chat").unwrap().providers, ["openai"]);
    let view = router.costs();
    let resolver = &view.snapshot.catalog;
    let chat = resolver.metadata("command-r-08-2024").unwrap();
    let azure = resolver.metadata("mistral/retained-mistral").unwrap();
    assert_eq!(chat.provider, "cohere_chat");
    assert_eq!(azure.provider, "mistral");
    let costs = router.cost_map_snapshot();
    assert!(!costs.entries.contains_key("mistral/retained-mistral"));
    assert!(!costs.entries.contains_key("command-r-08-2024"));
}

fn fill_history(router: &ProxyRouter, target: usize) {
    let mut initial = router.registry.lock().unwrap();
    let sets = &mut initial.provider_sets.sets;
    let count = sets.values().map(BTreeSet::len).sum::<usize>();
    let names = sets.entry(ProviderModelSet::Anthropic).or_default();
    names.extend((0..target.saturating_sub(count)).map(|id| format!("previous-{id}")));
}

#[test]
fn follow_bounds_provider_history_across_disjoint_catalogs() {
    let router =
        ProxyRouter::build_over(parts("[]"), Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    fill_history(&router, 19_998);
    swap(&router, r#"{"one":{"litellm_provider":"anthropic"}}"#);
    swap(&router, r#"{"two":{"litellm_provider":"openai"}}"#);
    let at_limit = router.costs();
    assert_eq!(at_limit.snapshot.catalog.entries.len(), 1);
    assert_eq!(at_limit.providers.len(), 19_999);
    assert_eq!((router.inferred)("one").as_deref(), Some("anthropic"));
    assert_eq!(
        (router.inferred)("previous-0").as_deref(),
        Some("anthropic")
    );
    swap(&router, r#"{"three":{"litellm_provider":"openai"}}"#);
    let registry = router.registry.lock().unwrap();
    let retained = &registry.provider_sets.sets[&ProviderModelSet::Anthropic];
    assert!(retained.is_empty());
    assert!((router.inferred)("one").is_none());
    assert_eq!((router.inferred)("three").as_deref(), Some("openai"));
    assert!(router.cost_map_snapshot().entries.contains_key("three"));
}

#[test]
fn follow_keeps_current_chat_membership_when_evicting_history() {
    let configured = parts(
        r#"[
        {"model_name":"bare","litellm_params":{"model":"x"}},
        {"model_name":"chat","litellm_params":{"model":"cohere/x"}}
    ]"#,
    );
    let router =
        ProxyRouter::build_over(configured, Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    swap(
        &router,
        r#"{"x":{"litellm_provider":"cohere","mode":"chat"}}"#,
    );
    assert_eq!(group(&router, "bare").unwrap().providers, ["cohere"]);
    fill_history(&router, 20_000);
    swap(
        &router,
        r#"{"x":{"litellm_provider":"cohere_chat","mode":"chat"}}"#,
    );
    assert!((router.inferred)("previous-0").is_none());
    assert_eq!(group(&router, "bare").unwrap().providers, ["cohere"]);
    assert_eq!(group(&router, "chat").unwrap().providers, ["cohere_chat"]);
    assert_eq!(
        (router.inferred)("cohere/x").as_deref(),
        Some("cohere_chat")
    );
}

#[rstest]
#[case::exact_limit(0x0200_0000, true)]
#[case::one_byte_over(0x0200_0001, false)]
fn follow_limits_the_total_bytes_of_provider_names(#[case] bytes: usize, #[case] fits: bool) {
    let mut sets = ProviderModelSets::default();
    sets.sets
        .entry(ProviderModelSet::CohereChat)
        .or_default()
        .insert("x".repeat(bytes));
    assert_eq!(follow::validate_history(&sets).is_ok(), fits);
}

#[test]
fn follow_registers_each_id_before_its_backend() {
    let router = ProxyRouter::build(parts(r#"[
        {"model_name":"first","litellm_params":{"model":"gpt-4o"},"model_info":{"id":"gpt-4o","max_input_tokens":100}},
        {"model_name":"second","litellm_params":{"model":"gpt-4o"},"model_info":{"id":"second","max_input_tokens":200}}
    ]"#)).unwrap();
    swap(&router, UPDATED);
    let backend = router.model_info("gpt-4o", None).unwrap();
    let limit = &backend["max_input_tokens"];
    assert_eq!(limit, &Json::Number(Number::from(200_u64)));
}

#[test]
fn follow_group_read_waits_for_matching_registry_and_resolver() {
    let router = ProxyRouter::build_over(
        parts(r#"[{"model_name":"waiting","litellm_params":{"model":"new-backend"}}]"#),
        Arc::default(),
        RouterMetadata::CostMapOnly,
    )
    .unwrap();
    let mut registry = router.registry.lock().unwrap();
    let ready = Barrier::new(2);
    let info = thread::scope(|scope| {
        let reader = scope.spawn(|| {
            ready.wait();
            group(&router, "waiting").unwrap()
        });
        ready.wait();
        let next = snapshot(UPDATED);
        router.lookup.model_cost.store(Arc::clone(&next));
        **registry = follow::follow_snapshot(&router, &registry, &next).unwrap();
        // The next publication is waiting for its own callback.
        router.lookup.model_cost.store(snapshot("{}"));
        drop(registry);
        reader.join().unwrap()
    });
    assert_eq!(info.providers, ["anthropic"]);
    assert!(info.supports_fast_mode);
}

#[test]
fn follow_does_not_restore_a_concurrently_deleted_deployment() {
    let router = ProxyRouter::build(parts(
        r#"[
        {"model_name":"old","litellm_params":{"model":"gpt-4o"},"model_info":{"id":"gone"}},
        {"model_name":"waiting","litellm_params":{"model":"new-backend"}}
    ]"#,
    ))
    .unwrap();
    let mut published = router.catalog.write().unwrap();
    thread::scope(|scope| {
        let reload = scope.spawn(|| swap(&router, UPDATED));
        while router.registry.held.try_lock().is_ok() {
            assert!(!reload.is_finished());
            thread::yield_now();
        }
        Arc::make_mut(&mut published).remove("gone", 0).unwrap();
        drop(published);
        reload.join().unwrap();
    });
    assert!(candidates(&router, "old").is_empty());
    assert_eq!(candidates(&router, "waiting").len(), 1);
    let registry = router.registry.lock().unwrap();
    assert!(!registry.model_cost.contains_key("gone"));
}

#[test]
fn follow_allows_runtime_entries_beyond_the_download_limit() {
    let router = ProxyRouter::build(parts(PAID)).unwrap();
    let mut raw =
        r#"{"large":{"litellm_provider":"openai","mode":"chat","description":""#.to_owned();
    raw.push_str(&"x".repeat(0x00FF_FFFC_usize.saturating_sub(raw.len())));
    raw.push_str(r#""}}"#);
    swap(&router, &raw);
    assert!(router.cost_map_snapshot().entries.contains_key("paid-id"));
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
    let mut held = router.catalog.write().unwrap();
    let catalog = Arc::make_mut(&mut held);
    catalog.remove("gone", 0).unwrap();
    catalog.models[0].litellm_params.clear();
    drop(held);
    let overrides = JsonObject::from_iter([(PRICE.to_owned(), Json::Number(Number::from(9_u64)))]);
    let mut pending = router.registry.lock().unwrap();
    pending
        .runtime_registered
        .insert("live-id".to_owned(), overrides);
    drop(pending);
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

#[test]
fn follow_preserves_chat_prefixes_independently_of_bare_cohere() {
    let configured = parts(
        r#"[
        {"model_name":"chat","litellm_params":{"model":"cohere/x"}},
        {"model_name":"alias","litellm_params":{"model":"cohere/old-x"}},
        {"model_name":"custom","litellm_params":{"custom_llm_provider":"cohere","model":"x"}},
        {"model_name":"bare","litellm_params":{"model":"x"}}
    ]"#,
    );
    let router =
        ProxyRouter::build_over(configured, Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    swap(
        &router,
        r#"{"x":{"litellm_provider":"cohere_chat","mode":"chat","aliases":["old-x"]}}"#,
    );
    swap(
        &router,
        r#"{"x":{"litellm_provider":"cohere","mode":"chat"}}"#,
    );
    assert_eq!(group(&router, "chat").unwrap().providers, ["cohere_chat"]);
    assert_eq!(group(&router, "alias").unwrap().providers, ["cohere_chat"]);
    assert_eq!(group(&router, "bare").unwrap().providers, ["cohere"]);
    assert_eq!(group(&router, "custom").unwrap().providers, ["cohere_chat"]);
    assert_eq!(
        (router.inferred)("cohere/x").as_deref(),
        Some("cohere_chat")
    );
    assert_eq!((router.inferred)("x").as_deref(), Some("cohere"));
}

#[test]
fn follow_resolves_expanded_wildcards_from_prefix_history() {
    let configured = parts(
        r#"[
        {"model_name":"cohere/*","litellm_params":{"model":"cohere/*"},"model_info":{"id":"wild"}},
        {"model_name":"azure/*","litellm_params":{"model":"azure/*"},"model_info":{"id":"cloud"}}
    ]"#,
    );
    let router =
        ProxyRouter::build_over(configured, Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    swap(
        &router,
        r#"{
        "x":{"litellm_provider":"cohere_chat","mode":"chat","aliases":["old-x"]},
        "mistral/y":{"litellm_provider":"mistral","aliases":["mistral/old-y"]}
    }"#,
    );
    swap(&router, "{}");
    assert_eq!(
        group(&router, "cohere/x").unwrap().providers,
        ["cohere_chat"]
    );
    assert_eq!(
        group(&router, "cohere/old-x").unwrap().providers,
        ["cohere_chat"]
    );
    assert_eq!(group(&router, "azure/old-y").unwrap().providers, ["openai"]);
    assert_eq!((router.inferred)("azure/x").as_deref(), Some("openai"));
    assert_eq!((router.inferred)("azure/y").as_deref(), Some("openai"));
    assert_eq!((router.inferred)("azure/other").as_deref(), Some("azure"));
    assert_eq!((router.inferred)("cohere/other").as_deref(), Some("cohere"));
}

#[test]
fn follow_combines_current_azure_metadata_with_historical_bare_names() {
    let router =
        ProxyRouter::build_over(parts("[]"), Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    swap(&router, r#"{"x":{"litellm_provider":"openai"}}"#);
    swap(&router, r#"{"mistral/x":{"litellm_provider":"mistral"}}"#);
    assert_eq!((router.inferred)("azure/x").as_deref(), Some("openai"));
    assert_eq!((router.inferred)("x").as_deref(), Some("openai"));
}

#[test]
fn follow_uses_mistral_only_for_prefix_normalization() {
    let configured = parts(r#"[{"model_name":"waiting","litellm_params":{"model":"x"}}]"#);
    let router =
        ProxyRouter::build_over(configured, Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    swap(&router, r#"{"x":{"litellm_provider":"mistral"}}"#);
    assert!((router.inferred)("x").is_none());
    assert_eq!(router.catalog_snapshot().provider_unresolved.len(), 1);
    swap(&router, r#"{"x":{"litellm_provider":"openrouter"}}"#);
    assert_eq!(group(&router, "waiting").unwrap().providers, ["openrouter"]);
    swap(&router, "{}");
    assert_eq!((router.inferred)("x").as_deref(), Some("openrouter"));
}

#[rstest]
#[case::prefix(r#"{"model":"cohere/x"}"#)]
#[case::custom(r#"{"model":"x","custom_llm_provider":"cohere"}"#)]
fn follow_rejects_cache_pricing_from_a_different_cohere_provider(#[case] params: &str) {
    let configured = parts(&format!(
        r#"[
        {{"model_name":"chat","litellm_params":{params},
         "model_info":{{"id":"paid-chat","input_cost_per_token":4}}}},
        {{"model_name":"bare","litellm_params":{{"model":"x"}}}}
    ]"#,
    ));
    let router =
        ProxyRouter::build_over(configured, Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    swap(
        &router,
        r#"{"x":{"litellm_provider":"cohere_chat","mode":"chat","input_cost_per_token":1,"cache_read_input_token_cost":2}}"#,
    );
    let cache = "cache_read_input_token_cost";
    let prices = router.cost_map_snapshot();
    let before: JsonObject = serde_json::from_str(prices.entries["paid-chat"].get()).unwrap();
    assert_eq!(before[cache], Json::Number(Number::from(2_u64)));
    swap(
        &router,
        r#"{"x":{"litellm_provider":"cohere","mode":"chat","input_cost_per_token":1,"cache_read_input_token_cost":7}}"#,
    );
    let costs = router.costs();
    let row: JsonObject = serde_json::from_str(costs.map.entries["paid-chat"].get()).unwrap();
    assert_eq!(price(&row), Decimal::from(4_u32));
    assert!(!row.contains_key(cache));
    assert_eq!(group(&router, "bare").unwrap().providers, ["cohere"]);
    assert_eq!(group(&router, "chat").unwrap().providers, ["cohere_chat"]);
    let resolution = router.lookup.resolution(&costs.snapshot);
    let provider = inferred_provider("cohere/x", &resolution).unwrap();
    assert_eq!(provider.slug(), "cohere_chat");
}

#[test]
fn follow_skips_oversized_providers_before_building_alias_entries() {
    let raw = br#"{
        "known":{"litellm_provider":"fireworks_ai-embedding-models","aliases":["valid"]},
        "other":{"litellm_provider":"fireworks_ai-embedding-modelsx","aliases":["first","second"]}
    }"#;
    let catalog = ModelCatalog::parse(raw, UnknownFields::Warn).unwrap();
    let aliases = alias_catalog(&catalog);
    assert_eq!(aliases.entries.len(), 1);
    assert_eq!(
        aliases.metadata("valid").unwrap().provider,
        "fireworks_ai-embedding-models"
    );
}

#[test]
fn follow_classifies_aliases_with_the_same_precedence_as_canonical_names() {
    let router =
        ProxyRouter::build_over(parts("[]"), Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    swap(
        &router,
        r#"{"old":{"litellm_provider":"cohere_chat","aliases":["x"]}}"#,
    );
    assert_eq!((router.inferred)("x").as_deref(), Some("cohere_chat"));
    swap(
        &router,
        r#"{"new":{"litellm_provider":"cohere","aliases":["x"]}}"#,
    );
    swap(&router, "{}");
    assert_eq!((router.inferred)("x").as_deref(), Some("cohere"));
    assert_eq!(
        (router.inferred)("cohere/x").as_deref(),
        Some("cohere_chat")
    );
}

#[test]
fn follow_resolves_bare_models_after_wildcard_expansion() {
    let configured = parts(
        r#"[
        {"model_name":"generic/*","litellm_params":{"model":"*"},"model_info":{"id":"wild"}},
        {"model_name":"explicit/*","litellm_params":{"model":"*","custom_llm_provider":"openai"},"model_info":{"id":"explicit"}}
    ]"#,
    );
    let router =
        ProxyRouter::build_over(configured, Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    swap(
        &router,
        r#"{"x":{"litellm_provider":"anthropic","mode":"chat"}}"#,
    );
    swap(&router, "{}");
    assert_eq!(
        group(&router, "generic/x").unwrap().providers,
        ["anthropic"]
    );
    assert_eq!(group(&router, "explicit/x").unwrap().providers, ["openai"]);
}

#[test]
fn follow_preserves_registered_provider_configuration() {
    let custom = "local-provider";
    let router = ProxyRouter::build_registered(
        parts("[]"),
        RouterMetadata::CostMapOnly,
        vec![custom.to_owned()],
    )
    .unwrap();
    swap(&router, UPDATED);
    let costs = router.costs();
    let resolution = router.lookup.resolution(&costs.snapshot);
    assert!(resolution.custom_providers.contains(custom));
}

#[test]
fn follow_does_not_store_an_oversized_active_batch_as_history() {
    let router =
        ProxyRouter::build_over(parts("[]"), Arc::default(), RouterMetadata::CostMapOnly).unwrap();
    let mut held = router.registry.lock().unwrap();
    let names = held
        .provider_sets
        .sets
        .entry(ProviderModelSet::Anthropic)
        .or_default();
    names.extend((0..20_001_usize).map(|id| format!("active-{id}")));
    router.refresh_cost_map(&held).unwrap();
    drop(held);
    assert_eq!(
        (router.inferred)("active-20000").as_deref(),
        Some("anthropic")
    );
    let retained = router.registry.lock().unwrap();
    follow::validate_history(&retained.provider_sets).unwrap();
}
