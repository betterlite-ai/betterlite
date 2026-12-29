use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Barrier};
use std::thread;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot as Deployments;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::GroupSources;
use betterlite_router::static_eligibility::tokens::TokenLimits as _;
use futures_util::FutureExt as _;
use rust_decimal::Decimal;
use serde_json::Number;

use super::load_config;
use crate::proxy_router::follow;
use crate::proxy_router::model_info::{
    InstalledRouter, RouterMetadata, RouterModelInfoLookup as _,
};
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
        providers: &ContextProviderResolver { resolution },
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
fn follow_refreshes_service_tiers_from_each_deployments_base_model() {
    let configured = parts(
        r#"[
            {"model_name":"by-params","litellm_params":{"model":"openai/one","base_model":"gpt-4o"},
             "model_info":{"id":"first","input_cost_per_token":4}},
            {"model_name":"by-info","litellm_params":{"model":"openai/two","base_model":"gpt-4o"},
             "model_info":{"id":"second","base_model":"gpt-4o-mini","input_cost_per_token":5}}
        ]"#,
    );
    let router = ProxyRouter::build(configured).unwrap();
    swap(
        &router,
        r#"{
            "gpt-4o":{"litellm_provider":"openai","mode":"chat","input_cost_per_token_priority":8},
            "gpt-4o-mini":{"litellm_provider":"openai","mode":"chat","input_cost_per_token_priority":9}
        }"#,
    );
    let costs = router.cost_map_snapshot();
    let first: JsonObject = serde_json::from_str(costs.entries["first"].get()).unwrap();
    let second: JsonObject = serde_json::from_str(costs.entries["second"].get()).unwrap();
    let tier = "input_cost_per_token_priority";
    assert_eq!(first[tier], Json::Number(Number::from(8_u64)));
    assert_eq!(second[tier], Json::Number(Number::from(9_u64)));
    assert_eq!(price(&first), Decimal::from(4_u32));
    assert_eq!(price(&second), Decimal::from(5_u32));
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
fn follow_resolves_wildcards_from_the_new_catalog() {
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
        *registry = follow::follow_snapshot(&router, &registry, &next).unwrap();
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
        while router.registry.try_lock().is_ok() {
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

mod membership;
