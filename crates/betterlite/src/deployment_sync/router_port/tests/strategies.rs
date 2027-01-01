use std::collections::BTreeMap;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::call_helpers::generic_params::normalize_generic_params;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::adaptive_classification::config::AdaptiveRouterPreferences;
use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::adaptive_selection::StateSnapshot;
use betterlite_router::adaptive_selection::snapshot::snapshot_cells;
use betterlite_router::bandit_math::{BanditCell, initial_cell};
use betterlite_router::catalog_updates::updater::CatalogEffects as _;
use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_router::strategy_registration::declarations::{Marker, declarations};
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router_ports::proxy_router::model_info::SelfHostedLookups;
use betterlite_sdk::router_completion::types::Selection;
use betterlite_server::app::inference::router_completion::router_completion;
use betterlite_server::routing::router_core::strategy_state::loggers::{
    LATENCY_NAME, LEAST_BUSY_NAME,
};
use betterlite_server::routing::strategy_registration::catalog::{CatalogError, catalog_config};
use betterlite_server::routing::strategy_registration::{start, strategy_snapshot};
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::logging_start::fill_registry;
use betterlite_server::server::shared_state::shared_from_process;
use betterlite_server::state::ServerState;
use betterlite_server_management::python_hooks::PythonHooks;
use jiff::tz::TimeZoneDatabase;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{
    HandleRouter, LiveRuntime, RouterSlots, backend_deployment, build, deployment, router,
    set_info, update,
};
use crate::deployment_sync::ports::DeploymentRouter as _;
use crate::deployment_sync::router_port::catalog::upsert_live;
use crate::deployment_sync::router_port::{Admission, UpsertError, reconcile};
use crate::lifespan::router_boot::tests::support::test_client;

const ADAPTIVE: &str = "auto_router/adaptive_router";
const TIERED: &str = "auto_router/complexity_router";

fn params(entry: &mut JsonObject) -> &mut JsonObject {
    let Some(Json::Object(fields)) = entry.get_mut("litellm_params") else {
        panic!("missing deployment parameters");
    };
    fields
}

fn adaptive(name: &str, id: &str) -> JsonObject {
    let mut entry = backend_deployment(name, id, ADAPTIVE);
    params(&mut entry).insert(
        "adaptive_router_config".to_owned(),
        serde_json::from_str(r#"{"available_models":["small","middle"]}"#).unwrap(),
    );
    set_info(&mut entry, "db_model", Json::Bool(true));
    entry
}

fn tiered(adaptive: bool) -> JsonObject {
    let mut entry = backend_deployment("tiers", "complex", TIERED);
    let config = format!(
        r#"{{"tiers":{{"SIMPLE":"small","MEDIUM":"middle"}},"adaptive":{adaptive},"deployment_affinity":false}}"#
    );
    params(&mut entry).insert(
        "complexity_router_config".to_owned(),
        serde_json::from_str(&config).unwrap(),
    );
    entry
}

fn audited_router() -> JsonObject {
    let mut row = adaptive("bandit", "db");
    let fields = params(&mut row);
    *fields = normalize_generic_params(fields).unwrap();
    params(&mut row).insert(
        "tags".to_owned(),
        serde_json::from_str(r#"["blue","west"]"#).unwrap(),
    );
    set_info(
        &mut row,
        "created_at",
        Json::Text("2026-03-04T00:00:00Z".to_owned()),
    );
    set_info(
        &mut row,
        "updated_at",
        Json::Text("2026-03-05T00:00:00Z".to_owned()),
    );
    set_info(&mut row, "created_by", Json::Text("admin".to_owned()));
    set_info(&mut row, "updated_by", Json::Text("owner".to_owned()));
    row
}

#[tokio::test]
async fn catalog_marker_matches_config() {
    let (handle, port) = router();
    port.build(build(vec![deployment("small", "base"), audited_router()]))
        .await;
    let snapshot = handle.get().unwrap().catalog_snapshot();
    let catalog = catalog_config(&snapshot.models).unwrap();
    let actual = declarations(&catalog).unwrap();
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }
        .load(
            "model_list:
  - model_name: small
    litellm_params: {model: openai/gpt-4o}
  - model_name: bandit
    litellm_params:
      model: auto_router/adaptive_router
      tags: [blue, west]
      adaptive_router_config: {available_models: [small, middle]}",
        )
        .unwrap();
    let expected = declarations(&config).unwrap();
    assert_eq!(actual.facts.models[0].model_name, "small");
    assert_eq!(actual.facts.models[1].model_name, "bandit");
    assert_eq!(actual.markers.len(), 1);
    let (found, wanted) = (&actual.markers[0], &expected.markers[0]);
    assert_eq!(found.key, wanted.key);
    assert_eq!(found.model, wanted.model);
    let (Marker::Adaptive(left), Marker::Adaptive(right)) = (&found.marker, &wanted.marker) else {
        panic!("expected two adaptive declarations");
    };
    assert_eq!(left, right);
}

async fn installed() -> (Arc<ServerState>, HandleRouter) {
    installed_with(vec![
        deployment("small", "base"),
        deployment("middle", "other"),
    ])
    .await
}

async fn installed_with(rows: Vec<JsonObject>) -> (Arc<ServerState>, HandleRouter) {
    let environment = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []")
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(&config, &executor, Arc::new(PythonHooks::new(None))).unwrap();
    let state = Arc::new(ServerState::new(&config, Arc::new(executor), shared));
    let slots = RouterSlots {
        handle: &state.shared.router,
        strategies: &state.shared.strategies,
    };
    let port = HandleRouter::new(
        slots,
        Arc::clone(&state.shared.live_secrets.environment),
        state.shared.secrets.as_ref().clone(),
        TimeZoneDatabase::from_env(),
        SelfHostedLookups {
            client: test_client(),
            credentials: SelfHostedCredentials::default(),
        },
    );
    port.build(build(rows)).await;
    start(&state).await.unwrap();
    (state, port)
}

fn snapshots(state: &ServerState) -> Vec<Vec<StateSnapshot>> {
    strategy_snapshot(state).unwrap().adaptive_snapshots()
}

fn assert_selectors(state: &ServerState, callbacks: &[&str], input: &[&str]) {
    let registry = state.shared.callbacks.read().unwrap();
    let selectors = |list| {
        registry
            .list_identities(list)
            .iter()
            .map(|identity| identity.class_name.as_str())
            .filter(|name| [LEAST_BUSY_NAME, LATENCY_NAME].contains(name))
            .collect::<Vec<_>>()
    };
    assert_eq!(selectors(CallbackList::Callbacks), callbacks);
    assert_eq!(selectors(CallbackList::Input), input);
}

#[tokio::test]
async fn strategy_switch_updates_an_existing_completion_on_selection() {
    let (state, port) = installed_with(vec![deployment("chat", "dep-a")]).await;
    fill_registry(&state.config, &state).unwrap();
    let completion = router_completion(&state).unwrap().completion;
    let request = serde_json::from_str::<JsonObject>(
        r#"{"model":"chat","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .unwrap();
    let selection = Selection("chat", &request["messages"], None, &request, None, None);
    let select = || completion.parts.routing.select(&selection);
    let mut runtime = RouterRuntimeSettings::default();
    let mut switch = |strategy: &str| {
        update(&port, &mut runtime, &[("routing_strategy", strategy)]).unwrap();
    };
    let original = select().await.unwrap();
    assert_eq!(original.model_info["id"], Json::Text("dep-a".to_owned()));
    assert_selectors(&state, &[], &[]);
    let busy = &[LEAST_BUSY_NAME];
    switch(r#""least-busy""#);
    assert_eq!(select().await.unwrap(), original);
    assert_selectors(&state, busy, busy);
    switch(r#""latency-based-routing""#);
    assert_selectors(&state, busy, busy);
    assert_eq!(select().await.unwrap(), original);
    assert_selectors(&state, &[LATENCY_NAME], &[]);
    switch(r#""least-busy""#);
    assert_eq!(select().await.unwrap(), original);
    assert_selectors(&state, busy, busy);
    switch(r#""simple-shuffle""#);
    assert_eq!(select().await.unwrap(), original);
    assert_selectors(&state, &[], &[]);
}

#[tokio::test]
async fn unset_slot_waits_for_start() {
    let (_handle, port) = router();
    port.build(build(Vec::new())).await;
    assert!(port.upsert_deployment(adaptive("bandit", "db")));
    assert_eq!(port.db_model("db"), Some(true));
    assert!(port.strategies.get().is_none());
    port.delete_deployment("db");
    assert!(port.model_ids().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn write_yields_the_worker() {
    let (state, port) = installed().await;
    let router = state.shared.router.get().unwrap();
    let (locked, holding) = oneshot::channel();
    let (progressed, progress) = mpsc::sync_channel(1);
    let mut jobs = JoinSet::new();
    let _holder = jobs.spawn_blocking(move || {
        let registry = router.registry.lock().unwrap();
        locked.send(()).unwrap();
        let yielded = progress.recv_timeout(Duration::from_secs(5)).is_ok();
        drop(registry);
        assert!(yielded, "the only runtime worker was blocked by the upsert");
    });
    holding.await.unwrap();
    let (started, writing) = oneshot::channel();
    let _write = jobs.spawn(async move {
        started.send(()).unwrap();
        assert!(port.upsert_deployment(adaptive("bandit", "db")));
    });
    writing.await.unwrap();
    let _probe = jobs.spawn(async move {
        let _delivered = progressed.try_send(());
    });
    while let Some(joined) = jobs.join_next().await {
        joined.unwrap();
    }
}

#[rstest]
#[case::upsert(true)]
#[case::delete(false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_releases_registry(#[case] adding: bool) {
    let (state, port) = installed().await;
    if !adding {
        assert!(port.upsert_deployment(adaptive("bandit", "db")));
    }
    let router = state.shared.router.get().unwrap();
    let before = router.live_snapshot();
    let mut edits = JoinSet::new();
    reconcile(|| {
        let reader = router.catalog.read().unwrap();
        edits.spawn_blocking(move || {
            if adding {
                assert!(port.upsert_deployment(adaptive("bandit", "db")));
            } else {
                port.delete_deployment("db");
            }
        });
        // The live costs swap before publication. A catalog reader must still be able to read the registry.
        let started = Instant::now();
        while Arc::ptr_eq(&before, &router.live_snapshot()) || router.registry.try_lock().is_err() {
            assert!(started.elapsed() < Duration::from_secs(10));
            thread::yield_now();
        }
        assert_eq!(reader.id_index.contains_key("db"), !adding);
        drop(reader);
    });
    edits.join_next().await.unwrap().unwrap();
    assert_eq!(
        router.catalog_snapshot().id_index.contains_key("db"),
        adding
    );
    assert_eq!(snapshots(&state).len(), usize::from(adding));
}

#[tokio::test]
async fn typed_rejection_after_restore() {
    let (state, port) = installed().await;
    assert!(port.upsert_deployment(tiered(true)));
    let mut invalid = adaptive("renamed", "complex");
    set_info(
        &mut invalid,
        "unknown_catalog_key",
        Json::Text("private".to_owned()),
    );
    let error = upsert_live(&port, invalid).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("model_list.2.model_info.unknown_catalog_key")
    );
    assert!(!error.to_string().contains("private"));
    let UpsertError::Rejected(CatalogError::Config(ConfigError::Unsupported { paths })) = error
    else {
        panic!("lost the configuration error");
    };
    assert_eq!(paths, ["model_list.2.model_info.unknown_catalog_key"]);
    assert_eq!(snapshots(&state)[0][0].router_name, "tiers");
    let missing = backend_deployment("broken", "bad", ADAPTIVE);
    assert!(matches!(
        upsert_live(&port, missing),
        Err(UpsertError::Rejected(CatalogError::Registration(
            RegistrationError::MissingAdaptiveConfig
        )))
    ));
}

#[tokio::test]
async fn literal_database_model_name() {
    let (state, port) = installed().await;
    let name = "os.environ/HOME";
    assert!(port.upsert_deployment(adaptive(name, "db")));
    assert_eq!(snapshots(&state)[0][0].router_name, name);
    port.delete_deployment("db");
    assert!(snapshots(&state).is_empty());
}

#[tokio::test]
async fn literal_backend_reference() {
    let (state, port) = installed().await;
    let name = "os.environ/HOME";
    let backend = serde_json::from_str(
        r#"{"model_name":"os.environ/HOME","litellm_params":{"model":"openai/gpt-4o"},
        "model_info":{"id":"priced","db_model":true,"input_cost_per_token":3,
        "adaptive_router_preferences":{"quality_tier":3}}}"#,
    )
    .unwrap();
    assert!(port.upsert_deployment(backend));
    let mut router = adaptive("choice", "router");
    params(&mut router).insert(
        "adaptive_router_config".to_owned(),
        serde_json::from_str(
            r#"{"available_models":["os.environ/HOME","os.environ/UNSET_MODEL_B10635"]}"#,
        )
        .unwrap(),
    );
    assert!(port.upsert_deployment(router));
    let held = snapshots(&state);
    let snapshot = &held[0][0];
    assert_eq!(
        snapshot.available_models,
        [name, "os.environ/UNSET_MODEL_B10635"]
    );
    assert_eq!(
        snapshot.model_costs,
        [(name.to_owned(), Decimal::from(3_i32))]
    );
    let preferences = AdaptiveRouterPreferences {
        quality_tier: 3,
        strengths: Vec::new(),
    };
    let expected = initial_cell(&preferences, RequestType::General).unwrap();
    let general = snapshot
        .cells
        .iter()
        .find(|cell| cell.model == name && cell.request_type == RequestType::General)
        .unwrap();
    assert_eq!(general.alpha.to_bits(), expected.alpha.to_bits());
}

#[tokio::test]
async fn configured_backend_reference() {
    let (_state, port) = installed().await;
    let mut configured = adaptive("other", "config");
    set_info(&mut configured, "db_model", Json::Bool(false));
    params(&mut configured).insert(
        "adaptive_router_config".to_owned(),
        serde_json::from_str(r#"{"available_models":["os.environ/=UNSET"]}"#).unwrap(),
    );
    assert!(matches!(
        upsert_live(&port, configured),
        Err(UpsertError::Rejected(CatalogError::Config(
            ConfigError::MissingEnvironment { .. }
        )))
    ));
}

#[tokio::test]
async fn literal_dimension_matchers() {
    let (state, port) = installed().await;
    let mut entry = tiered(false);
    set_info(&mut entry, "db_model", Json::Bool(true));
    params(&mut entry).insert(
        "complexity_router_config".to_owned(),
        serde_json::from_str(
            r#"{"tiers":{"SIMPLE":"small","MEDIUM":"middle"},"classifier_type":"heuristic",
                "code_keywords":["os.environ/HOME"],
                "custom_dimensions":[{"name":"special","weight":0.2,
                    "keywords":["os.environ/UNSET_MODEL_B10635"],
                    "patterns":["os.environ/HOME"]}]}"#,
        )
        .unwrap(),
    );
    assert!(port.upsert_deployment(entry));
    let registered = strategy_snapshot(&state).unwrap();
    let scoring = &registered.complexity.entries["tiers"][0].strategy.scoring;
    assert_eq!(scoring.code_keywords, ["os.environ/HOME"]);
    assert_eq!(scoring.custom_dimensions.len(), 1);
    let dimension = &scoring.custom_dimensions[0];
    assert_eq!(dimension.keywords, ["os.environ/UNSET_MODEL_B10635"]);
    assert_eq!(dimension.patterns, ["os.environ/HOME"]);
}

#[tokio::test]
async fn literal_tier_references() {
    let (state, port) = installed().await;
    let mut entry = tiered(true);
    set_info(&mut entry, "db_model", Json::Bool(true));
    params(&mut entry).insert(
        "complexity_router_config".to_owned(),
        serde_json::from_str(r#"{"tiers":{"SIMPLE":"os.environ/HOME","MEDIUM":["os.environ/PLAIN","os.environ/OTHER"]},"adaptive":true,"deployment_affinity":false}"#).unwrap(),
    );
    assert!(port.upsert_deployment(entry));
    assert_eq!(
        snapshots(&state)[0][0].available_models,
        ["os.environ/HOME", "os.environ/PLAIN", "os.environ/OTHER"]
    );
}

#[tokio::test]
async fn detailed_tier_matches_config() {
    let config = r#"{"tiers":{"SIMPLE":"os.environ/HOME","MEDIUM":["os.environ/PLAIN",{"model_name":"os.environ/OBJECT"}]},"adaptive":true,"deployment_affinity":false}"#;
    let (state, port) = installed().await;
    let mut entry = tiered(true);
    set_info(&mut entry, "db_model", Json::Bool(true));
    params(&mut entry).insert(
        "complexity_router_config".to_owned(),
        serde_json::from_str(config).unwrap(),
    );
    assert!(port.upsert_deployment(entry));
    assert_eq!(
        snapshots(&state)[0][0].available_models,
        ["os.environ/HOME", "os.environ/PLAIN", "os.environ/OBJECT"]
    );
    let source = format!(
        "model_list:\n  - model_name: tiers\n    litellm_params:\n      model: {TIERED}\n      complexity_router_config: {config}"
    );
    let lookup = BTreeMap::from([
        ("HOME".to_owned(), "os.environ/HOME".to_owned()),
        ("OBJECT".to_owned(), "os.environ/OBJECT".to_owned()),
    ]);
    let expected = ConfigLoader { lookup }.load(&source).unwrap();
    let snapshot = state.shared.router.get().unwrap().catalog_snapshot();
    let catalog = catalog_config(&snapshot.models).unwrap();
    assert_eq!(
        catalog.sections.tier_definitions.deployments.last(),
        expected.sections.tier_definitions.deployments.first()
    );
}

#[tokio::test]
async fn occupied_slot_ignores_weights() {
    let (state, port) = installed().await;
    assert!(port.upsert_deployment(adaptive("shared", "first")));
    let initial = snapshots(&state);
    let mut second = adaptive("shared", "second");
    params(&mut second).insert(
        "adaptive_router_config".to_owned(),
        serde_json::from_str(
            r#"{"available_models":["middle"],"weights":{"quality":0.6,"cost":0.6}}"#,
        )
        .unwrap(),
    );
    assert!(port.upsert_deployment(second));
    assert!(port.model_ids().contains("second"));
    assert_eq!(snapshots(&state), initial);
    assert!(port.upsert_deployment(adaptive("other", "third")));
    assert_eq!(snapshots(&state).len(), 2);
}

#[tokio::test]
async fn only_consumer_checks_prefs() {
    let (state, port) = installed().await;
    let mut unrelated = deployment("unused", "unrelated");
    set_info(&mut unrelated, "db_model", Json::Bool(true));
    set_info(
        &mut unrelated,
        "adaptive_router_preferences",
        serde_json::from_str(r#"{"quality_tier":4}"#).unwrap(),
    );
    assert!(port.upsert_deployment(unrelated));
    assert!(port.upsert_deployment(adaptive("valid", "first")));
    let mut consumer = adaptive("broken", "bad");
    params(&mut consumer).insert(
        "adaptive_router_config".to_owned(),
        serde_json::from_str(r#"{"available_models":["unused"]}"#).unwrap(),
    );
    assert!(matches!(
        upsert_live(&port, consumer),
        Err(UpsertError::Rejected(CatalogError::Registration(
            RegistrationError::AdaptiveConfig(_)
        )))
    ));
    assert!(port.model_ids().contains("unrelated"));
    assert!(!port.model_ids().contains("bad"));
    assert_eq!(snapshots(&state).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn priced_backend_and_second_id() {
    let (state, port) = installed().await;
    let mut backend = deployment("small", "base");
    params(&mut backend).insert(
        "output_cost_per_token".to_owned(),
        serde_json::from_str("0.001").unwrap(),
    );
    params(&mut backend).insert(
        "tiered_pricing".to_owned(),
        serde_json::from_str(
            r#"[{"range":[1,100],"cache_creation_input_token_cost_above_1hr":0.007,"label":"standard"}]"#,
        )
        .unwrap(),
    );
    assert!(port.upsert_deployment(backend));
    assert!(port.upsert_deployment(adaptive("shared", "db")));
    let original = snapshots(&state);
    assert_eq!(original.len(), 1);
    assert!(port.upsert_deployment(backend_deployment("shared", "second", ADAPTIVE)));
    assert!(port.model_ids().contains("second"));
    assert_eq!(snapshots(&state), original);
    let mut different = backend_deployment("shared", "bad", ADAPTIVE);
    params(&mut different).insert(
        "tags".to_owned(),
        serde_json::from_str(r#"["green"]"#).unwrap(),
    );
    assert!(!port.upsert_deployment(different));
}

#[tokio::test]
async fn adaptive_add_delete_and_reuse() {
    let (state, port) = installed().await;
    assert!(port.upsert_deployment(adaptive("bandit", "db")));
    let added = snapshots(&state);
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].len(), 1);
    assert_eq!(added[0][0].router_name, "bandit");
    assert_eq!(added[0][0].available_models, ["small", "middle"]);
    let published = strategy_snapshot(&state).unwrap();
    assert!(port.upsert_deployment(deployment("bandit", "regular")));
    port.delete_deployment("regular");
    assert!(Arc::ptr_eq(&published, &strategy_snapshot(&state).unwrap()));
    assert_eq!(snapshots(&state), added);
    port.delete_deployment("db");
    assert!(snapshots(&state).is_empty());
    assert!(port.upsert_deployment(adaptive("bandit", "next")));
    assert_eq!(snapshots(&state), added);
}

#[tokio::test]
async fn placement_uses_catalog_prices() {
    // Only the last row with the same id is indexed for replacement.
    let mut priced = deployment("small", "complex");
    set_info(
        &mut priced,
        "input_cost_per_token",
        Json::Number(serde_json::Number::from(1_i32)),
    );
    let mut replaced = deployment("middle", "complex");
    set_info(
        &mut replaced,
        "input_cost_per_token",
        Json::Number(serde_json::Number::from(2_i32)),
    );
    let (state, port) = installed_with(vec![priced, replaced]).await;
    assert!(port.upsert_deployment(tiered(true)));
    let placement = snapshots(&state);
    let costs = &placement[0][0].model_costs;
    assert!(costs.contains(&("small".to_owned(), Decimal::ONE)));
    assert!(!costs.contains(&("middle".to_owned(), Decimal::from(2_i32))));
}

#[rstest]
#[case::with_placement(true)]
#[case::without_placement(false)]
#[tokio::test]
async fn complexity_placement(#[case] enabled: bool) {
    let (state, port) = installed().await;
    assert!(port.upsert_deployment(tiered(enabled)));
    let added = strategy_snapshot(&state).unwrap();
    assert_eq!(added.complexity.entries["tiers"].len(), 1);
    let all = added.adaptive_snapshots();
    assert_eq!(all.len(), usize::from(enabled));
    if enabled {
        assert_eq!(all[0][0].router_name, "tiers");
        assert!(all[0][0].available_models.contains(&"small".to_owned()));
    }
    port.delete_deployment("complex");
    assert!(snapshots(&state).is_empty());
    assert!(
        strategy_snapshot(&state)
            .unwrap()
            .complexity
            .entries
            .is_empty()
    );
    assert!(port.upsert_deployment(tiered(enabled)));
}

#[tokio::test]
async fn only_changed_routers_rebuild() {
    let (state, port) = installed().await;
    let mut first = adaptive("first", "id");
    assert!(port.upsert_deployment(first.clone()));
    let initial = snapshots(&state);
    let posterior = BanditCell::new(12.0_f64, 5.0_f64).unwrap();
    let learned = snapshot_cells([(RequestType::General, "small", &posterior)]);
    let registered = strategy_snapshot(&state).unwrap();
    registered.adaptive.entries["first"][0]
        .strategy
        .adopt_cells(&learned);
    assert!(!port.upsert_deployment(first.clone()));
    assert!(Arc::ptr_eq(
        &registered,
        &strategy_snapshot(&state).unwrap()
    ));
    assert!(port.upsert_deployment(adaptive("second", "next")));
    let both = snapshots(&state);
    assert_eq!(both.len(), 2);
    assert!(both[0][0].cells.contains(&learned[0]));
    assert_ne!(initial[0], both[0]);
    set_info(&mut first, "display_name", Json::Text("changed".to_owned()));
    assert!(port.upsert_deployment(first));
    let edited = snapshots(&state);
    assert_eq!(edited.len(), 2);
    assert_eq!(edited[0], both[1]);
    assert_eq!(edited[1], initial[0]);
}

#[tokio::test]
async fn replacement_uses_the_old_tags() {
    let (state, port) = installed().await;
    let mut first = adaptive("shared", "db");
    let tags = serde_json::from_str(r#"["blue","west"]"#).unwrap();
    params(&mut first).insert("tags".to_owned(), tags);
    assert!(port.upsert_deployment(first));
    let mut sibling = adaptive("shared", "other-id");
    let reversed = serde_json::from_str(r#"["west","blue"]"#).unwrap();
    params(&mut sibling).insert("tags".to_owned(), reversed);
    assert!(port.upsert_deployment(sibling));
    assert_eq!(snapshots(&state)[0].len(), 2);
    assert!(port.upsert_deployment(deployment("regular", "db")));
    let held = strategy_snapshot(&state).unwrap();
    let remaining = &held.adaptive.entries["shared"];
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].tags, ["west", "blue"]);
}

#[tokio::test]
async fn failed_edit_restores_strategy() {
    let (state, port) = installed().await;
    assert!(port.upsert_deployment(tiered(true)));
    let original = snapshots(&state);
    assert_eq!(original.len(), 1);
    let invalid = backend_deployment("tiers", "complex", "auto_router/quality_router");
    assert!(!port.upsert_deployment(invalid));
    assert_eq!(snapshots(&state), original);
    let bad = backend_deployment("broken", "bad", ADAPTIVE);
    assert!(!port.upsert_deployment(bad));
    assert!(!port.model_ids().contains("bad"));
    assert_eq!(snapshots(&state), original);
}

#[tokio::test]
async fn release_drains_semantic_tasks() {
    let (state, port) = installed().await;
    let semantic = serde_json::from_str(
        r#"{"model_name":"routes","model_info":{"id":"sem"},
            "litellm_params":{"model":"auto_router/semantic",
              "auto_router_config":"{\"routes\":[{\"name\":\"small\",\"utterances\":[\"hello\"]}]}",
              "auto_router_default_model":"middle","auto_router_embedding_model":"embed"}}"#,
    )
    .unwrap();
    assert!(port.upsert_deployment(semantic));
    let published = strategy_snapshot(&state).unwrap();
    let tracker = &published.semantic.entries["routes"][0].strategy.tasks;
    assert!(!tracker.is_closed());
    let quality = serde_json::from_str(
        r#"{"model_name":"routes","model_info":{"id":"sem"},
            "litellm_params":{"model":"auto_router/quality_router",
              "quality_router_config":{"available_models":[],"default_model":"small"}}}"#,
    )
    .unwrap();
    assert!(port.upsert_deployment(quality));
    timeout(Duration::from_secs(2), tracker.wait())
        .await
        .unwrap();
    let replaced = strategy_snapshot(&state).unwrap();
    assert!(replaced.semantic.entries.is_empty());
    assert_eq!(replaced.quality.entries["routes"].len(), 1);
    port.delete_deployment("sem");
    assert!(
        strategy_snapshot(&state)
            .unwrap()
            .quality
            .entries
            .is_empty()
    );
}

#[tokio::test]
async fn previous_router_triggers_pass() {
    let (state, port) = installed().await;
    assert!(port.upsert_deployment(adaptive("shared", "db")));
    assert!(port.upsert_deployment(adaptive("shared", "twin")));
    assert_eq!(snapshots(&state)[0].len(), 1);
    assert!(port.upsert_deployment(deployment("ordinary", "db")));
    let active = snapshots(&state);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0][0].router_name, "shared");
}

#[rstest]
#[case::dedicated(adaptive("bandit", "db"), true)]
#[case::placement(tiered(true), true)]
#[case::fixed_tiers(tiered(false), false)]
#[case::ordinary(deployment("chat", "regular"), false)]
#[tokio::test]
async fn finalize_participation(#[case] row: JsonObject, #[case] expected: bool) {
    let (handle, port) = router();
    port.build(build(vec![row])).await;
    let installed = handle.get().unwrap();
    let snapshot = installed.catalog_snapshot();
    let cost = installed.lookup.model_cost.load();
    let resolution = installed.lookup.resolution(&cost);
    let runtime = LiveRuntime {
        router: &installed,
        router_handle: &handle,
        strategies: port.strategies.get(),
        admission: Admission::default(),
        environment: None,
        timezones: &port.timezones,
        resolution: &resolution,
    };
    assert_eq!(
        runtime.participates_in_adaptive(&snapshot.models[0]),
        expected
    );
}
