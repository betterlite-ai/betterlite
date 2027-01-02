#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::health_probe_policy::Settings as ProbePolicy;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::ptu::store::sleeper::Sleeper as _;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use futures_util::future::join;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio::time::{Instant, sleep, timeout};
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use super::{DatabaseHealthProbe, ShutdownSleeper};
use crate::health_cycle::ports::{ProbeFailure, ProbeRequest, ProbeResponse, ProviderHealth};
use crate::health_probe_settings::targeting::health_check_eligible;
use crate::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};
use crate::health_shared::background::DeploymentSource as _;
use crate::health_shared::probe::{SharedHealthProbe as _, SharedProbeCall};
use crate::health_status_routes::state::{CycleCatalog, HealthCycleState, RandomSource};
use crate::proxy_router::tests::router_over;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;
use crate::state::health::background_probe;

const COMPLEXITY_ROUTER: &str = r#"{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"leaf"}}}"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Case {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Case {
    async fn new() -> Self {
        let url = Environment::parse_from(["database-probe"])
            .url
            .map(SecretString::from);
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), Vec::new())
            .resolve()
            .await
            .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .build()
            .unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        self.fixture.close_async().await.unwrap();
    }
}

struct RecordingProvider {
    failing: Vec<String>,
    calls: Mutex<Vec<String>>,
}

impl RecordingProvider {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ProviderHealth for RecordingProvider {
    async fn check(&self, request: ProbeRequest) -> Result<ProbeResponse, ProbeFailure> {
        let model = match request.params.get("model") {
            Some(Json::Text(model)) => model.clone(),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => String::new(),
        };
        self.calls.lock().unwrap().push(model.clone());
        if self.failing.contains(&model) {
            return Err(ProbeFailure {
                message: "the provider failed".to_owned(),
                status_code: 400_u16,
                raw_request_typed_dict: None,
            });
        }
        Ok(ProbeResponse::default())
    }
}

struct SeededRandom(u64);

impl RandomSource for SeededRandom {
    fn generator(&self) -> Result<StdRng, SysError> {
        Ok(StdRng::seed_from_u64(self.0))
    }
}

struct FailingRandom;

impl RandomSource for FailingRandom {
    fn generator(&self) -> Result<StdRng, SysError> {
        Err(SysError::new_custom(1_u16))
    }
}

struct Idle;

impl InFlightCounter for Idle {
    fn in_flight_requests(&self) -> u64 {
        0_u64
    }
}

fn recording_provider(failing: Vec<&str>) -> Arc<RecordingProvider> {
    Arc::new(RecordingProvider {
        failing: failing.into_iter().map(str::to_owned).collect(),
        calls: Mutex::new(Vec::new()),
    })
}

fn health_probe(
    database: Option<Arc<PostgresStore>>,
    provider: Arc<RecordingProvider>,
    random: Arc<dyn RandomSource>,
) -> DatabaseHealthProbe {
    DatabaseHealthProbe {
        database,
        cycle: Arc::new(ArcSwap::from_pointee(HealthCycleState {
            provider,
            models: Arc::new(ModelCatalog::default()),
            policy: ProbePolicy::default(),
            catalog: None,
            random,
        })),
        tasks: TaskTracker::new(),
        deadline_seconds: 5.0_f64,
    }
}

fn idle_probe(database: Option<Arc<PostgresStore>>) -> DatabaseHealthProbe {
    health_probe(
        database,
        recording_provider(Vec::new()),
        Arc::new(SeededRandom(7_u64)),
    )
}

fn deployment(params: JsonObject, id: &str) -> DeploymentSpec {
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), Json::Text(id.to_owned()));
    DeploymentSpec::new(
        "gpt".to_owned(),
        params,
        info,
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

fn deployment_named(model: &str, id: &str) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    deployment(params, id)
}

fn probe_call(models: &[DeploymentSpec]) -> SharedProbeCall<'_> {
    SharedProbeCall {
        models,
        details: false,
        max_concurrency: None,
        skip_disabled: false,
        instrumentation: None,
    }
}

fn row_model_id(row: &JsonObject) -> Option<&str> {
    match row.get("model_id") {
        Some(Json::Text(id)) => Some(id.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn row_exception_status(row: &JsonObject) -> Option<u64> {
    match row.get("exception_status") {
        Some(Json::Number(number)) => number.as_u64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

#[tokio::test]
async fn database_probe_answers_healthy_on_a_live_pool() {
    let case = Case::new().await;
    idle_probe(Some(Arc::clone(&case.store)))
        .database_ready()
        .await
        .unwrap();
    case.close().await;
}

#[tokio::test]
async fn database_probe_answers_unconnected_without_a_database() {
    let error = idle_probe(None).database_ready().await.unwrap_err();
    assert_eq!(error.status_code, 500_u16);
    assert_eq!(
        error.message,
        "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
}

#[tokio::test]
async fn database_probe_answers_unconnected_on_a_store_without_a_pool() {
    let probe = idle_probe(Some(Arc::new(PostgresStore { pool: None })));
    let error = probe.database_ready().await.unwrap_err();
    assert_eq!(error.status_code, 500_u16);
    assert_eq!(
        error.message,
        "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
}

#[tokio::test]
async fn database_probe_answers_unhealthy_on_a_closed_pool() {
    let case = Case::new().await;
    let probe = idle_probe(Some(Arc::clone(&case.store)));
    case.store.pool.as_ref().unwrap().close();
    yield_now().await;
    let error = probe.database_ready().await.unwrap_err();
    assert_eq!(error.status_code, 500_u16);
    assert!(!error.message.is_empty());
    case.close().await;
}

#[tokio::test]
async fn database_probe_reports_the_deadline_when_the_pool_is_exhausted() {
    let case = Case::new().await;
    let mut probe = idle_probe(Some(Arc::clone(&case.store)));
    probe.deadline_seconds = 0.05_f64;
    let pool = case.store.pool.as_ref().unwrap();
    let held = (pool.get().await.unwrap(), pool.get().await.unwrap());
    let error = probe.database_ready().await.unwrap_err();
    assert_eq!(error.status_code, 500_u16);
    assert_eq!(error.message, "database health did not finish within 0.05s");
    drop(held);
    case.close().await;
}

#[tokio::test]
async fn database_probe_rejects_an_unrepresentable_deadline() {
    let case = Case::new().await;
    let mut probe = idle_probe(Some(Arc::clone(&case.store)));
    probe.deadline_seconds = 1.0e30_f64;
    let pool = case.store.pool.as_ref().unwrap();
    let held = (pool.get().await.unwrap(), pool.get().await.unwrap());
    let error = timeout(Duration::from_secs(1), probe.database_ready())
        .await
        .expect("an unrepresentable deadline fails before polling the pool")
        .unwrap_err();
    assert_eq!(error.status_code, 500_u16);
    assert!(
        error
            .message
            .contains("database health has an unrepresentable deadline"),
        "{}",
        error.message
    );
    drop(held);
    case.close().await;
}

#[tokio::test]
async fn database_probe_evaluates_each_deployment_through_the_provider() {
    let provider = recording_provider(vec!["openai/failing"]);
    let probe = health_probe(None, Arc::clone(&provider), Arc::new(SeededRandom(7_u64)));
    let models = [
        deployment_named("openai/gpt-4o-mini", "model-1"),
        deployment_named("openai/failing", "model-2"),
    ];
    let result = probe.probe(probe_call(&models)).await.unwrap();
    assert_eq!(result.healthy_endpoints.len(), 1_usize);
    assert_eq!(row_model_id(&result.healthy_endpoints[0]), Some("model-1"));
    assert_eq!(result.unhealthy_endpoints.len(), 1_usize);
    assert_eq!(
        row_model_id(&result.unhealthy_endpoints[0]),
        Some("model-2")
    );
    assert_eq!(
        row_exception_status(&result.unhealthy_endpoints[0]),
        Some(400_u64)
    );
    let failure = &result.exceptions_by_model_id["model-2"];
    assert_eq!(failure.status_code, 400_u16);
    assert_eq!(failure.message, "the provider failed");
    let calls = provider.calls();
    assert_eq!(calls.len(), 2_usize);
    assert!(calls.iter().any(|model| model == "openai/gpt-4o-mini"));
    assert!(calls.iter().any(|model| model == "openai/failing"));
}

#[tokio::test]
async fn database_probe_uses_the_cycle_catalog_for_strategy_router_verdicts() {
    let provider = recording_provider(Vec::new());
    let probe = health_probe(None, Arc::clone(&provider), Arc::new(SeededRandom(7_u64)));
    let mut snapshot = probe.cycle.load_full();
    Arc::make_mut(&mut snapshot).catalog = Some(CycleCatalog {
        handle: Arc::new(CatalogHandle::from_pointee(DeploymentCatalog::default())),
        aliases: Arc::new(AliasMap::new()),
        routing_groups: Arc::new(RoutingGroupIndex::default()),
        inferred_provider: Arc::new(|_: &str| None),
    });
    probe.cycle.store(snapshot);
    let params: JsonObject = serde_json::from_str(COMPLEXITY_ROUTER).unwrap();
    let models = [deployment(params, "outer-id")];
    let result = probe.probe(probe_call(&models)).await.unwrap();
    assert!(result.healthy_endpoints.is_empty());
    assert_eq!(result.unhealthy_endpoints.len(), 1_usize);
    assert_eq!(
        row_model_id(&result.unhealthy_endpoints[0]),
        Some("outer-id")
    );
    assert!(provider.calls().is_empty());
}

#[tokio::test]
async fn database_probe_deduplicates_deployments_by_id() {
    let provider = recording_provider(Vec::new());
    let probe = health_probe(None, Arc::clone(&provider), Arc::new(SeededRandom(7_u64)));
    let models = [
        deployment_named("openai/gpt-4o-mini", "model-1"),
        deployment_named("openai/gpt-4o-mini", "model-1"),
    ];
    let result = probe.probe(probe_call(&models)).await.unwrap();
    assert_eq!(result.healthy_endpoints.len(), 1_usize);
    assert!(result.unhealthy_endpoints.is_empty());
    assert_eq!(provider.calls().len(), 1_usize);
}

#[tokio::test]
async fn database_probe_marks_deployments_unhealthy_when_the_random_source_fails() {
    let provider = recording_provider(Vec::new());
    let probe = health_probe(None, Arc::clone(&provider), Arc::new(FailingRandom));
    let models = [deployment_named("openai/gpt-4o-mini", "model-1")];
    let result = probe.probe(probe_call(&models)).await.unwrap();
    assert!(result.healthy_endpoints.is_empty());
    assert_eq!(result.unhealthy_endpoints.len(), 1_usize);
    assert_eq!(
        row_model_id(&result.unhealthy_endpoints[0]),
        Some("model-1")
    );
    assert_eq!(
        row_exception_status(&result.unhealthy_endpoints[0]),
        Some(500_u64)
    );
    let failure = &result.exceptions_by_model_id["model-1"];
    assert_eq!(failure.status_code, 500_u16);
    assert_eq!(failure.message, "the health check random source failed");
    assert_eq!(provider.calls().len(), 0_usize);
}

#[tokio::test]
async fn database_probe_router_source_is_empty_without_a_router() {
    let state = state_for(&empty_config());
    let (_, source) = background_probe(&state);
    assert!(source.snapshot().is_none());
}

#[tokio::test]
async fn database_probe_reuses_the_native_provider_only_within_one_server() {
    let state = state_for(&empty_config());
    let (first, _) = background_probe(&state);
    let (second, _) = background_probe(&state);
    let other_server = state_for(&empty_config());
    let (other, _) = background_probe(&other_server);
    let original = first.cycle.load_full();
    assert!(Arc::ptr_eq(
        &original.provider,
        &second.cycle.load().provider
    ));
    assert!(!Arc::ptr_eq(
        &original.provider,
        &other.cycle.load().provider
    ));
}

// Production installs full ModelEntry rows from the startup document or database.
pub(crate) fn install_deployments(state: &ServerState, rows: &str) {
    let entries = serde_saphyr::from_str(rows).unwrap();
    let router = router_over(&state.config, entries);
    assert!(state.shared.router.install(router));
}

#[tokio::test]
async fn database_probe_replacement_can_remove_the_disable_flag() {
    let rows = "  - model_name: live
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: fixed, disable_background_health_check: true}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!("model_list:\n{rows}"))
    .unwrap();
    let state = state_for(&config);
    install_deployments(&state, rows);
    let (_, source) = background_probe(&state);
    assert!(health_check_eligible(&source.snapshot().unwrap(), true).is_empty());
    let router = state.shared.router.get().unwrap();
    {
        let mut catalog = router.catalog.write().unwrap();
        let slot = &mut Arc::make_mut(&mut catalog).models[0];
        let mut replacement = slot.clone();
        replacement
            .model_info
            .shift_remove("disable_background_health_check");
        *slot = replacement;
    }
    let eligible = health_check_eligible(&source.snapshot().unwrap(), true);
    assert_eq!(eligible.len(), 1);
    assert_eq!(eligible[0].id(), Some("fixed"));
}

#[tokio::test]
async fn database_probe_router_source_lists_the_router_deployments() {
    let rows = "  - model_name: gpt-4o
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: dep-1, mode: chat}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!(
        "model_list:\n{rows}\nrouter_settings:\n  model_group_alias: {{alias: gpt-4o}}\n"
    ))
    .unwrap();
    let state = state_for(&config);
    let (probe, source) = background_probe(&state);
    install_deployments(&state, rows);
    let listed = source.snapshot().unwrap();
    let first = probe.cycle.load_full();
    assert_eq!(listed.len(), 1_usize);
    assert_eq!(listed[0].model_name, "gpt-4o");
    assert_eq!(listed[0].model_info["mode"], Json::Text("chat".to_owned()));
    let router = state.shared.router.get().unwrap();
    {
        let mut catalog = router.catalog.write().unwrap();
        let row = &mut Arc::make_mut(&mut catalog).models[0];
        row.model_info
            .insert("mode".to_owned(), Json::Text("responses".to_owned()));
    }
    let updated = source.snapshot().unwrap();
    assert_eq!(
        updated[0].model_info["mode"],
        Json::Text("responses".to_owned())
    );
    {
        let mut catalog = router.catalog.write().unwrap();
        Arc::make_mut(&mut catalog).remove("dep-1", 0).unwrap();
    }
    assert!(source.snapshot().unwrap().is_empty());
    let last = probe.cycle.load_full();
    let refreshed = last.catalog.as_ref().unwrap().handle.load();
    assert!(refreshed.models.is_empty());
    let original = first.catalog.as_ref().unwrap().handle.load();
    assert_eq!(original.models[0].id(), Some("dep-1"));
}

#[tokio::test]
async fn database_probe_keeps_configured_fields_after_group_filtering() {
    let fields = r#"{
        "mode": "completion", "health_check_timeout": 4.5,
        "health_check_model": "alternate", "health_check_voice": "test",
        "health_check_max_tokens": 0, "health_check_max_tokens_reasoning": 1,
        "health_check_max_tokens_non_reasoning": 2, "health_check_reasoning_effort": "low",
        "health_check_supports_max_tokens": false, "disable_background_health_check": false,
        "health_check_params": {"temperature": 0}
    }"#;
    let deployments = format!(
        "  - model_name: excluded
    litellm_params: {{model: openai/gpt-4o}}
    model_info: {{id: ignored, mode: chat}}
  - model_name: configured
    litellm_params: {{model: openai/gpt-3.5-turbo-instruct}}
    model_info: {fields}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!("general_settings: {{background_health_check_model_groups: [configured]}}\nmodel_list:\n{deployments}"))
    .unwrap();
    let state = state_for(&config);
    install_deployments(&state, &deployments);
    let expected = serde_json::from_str::<JsonObject>(fields).unwrap();
    let (_, source) = background_probe(&state);
    let rows = source.snapshot().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.model_name, "configured");
    assert!(row.id().is_some());
    let mut actual = row.model_info.clone();
    actual.retain(|name, _| expected.contains_key(name));
    assert_eq!(actual, expected);
}

fn shutdown_sleeper() -> (ShutdownSleeper, Arc<ShutdownState>, TaskTracker) {
    let shutdown = Arc::new(ShutdownState::new(Arc::new(Idle), Duration::ZERO));
    let tasks = TaskTracker::new();
    let sleeper = ShutdownSleeper {
        shutdown: Arc::clone(&shutdown),
        tasks: tasks.clone(),
        server: TaskTracker::new(),
    };
    (sleeper, shutdown, tasks)
}

#[tokio::test(start_paused = true)]
async fn database_probe_sleeper_waits_the_whole_interval_before_shutdown() {
    let (mut sleeper, _shutdown, tasks) = shutdown_sleeper();
    let started = Instant::now();
    sleeper.sleep(Duration::from_millis(250)).await;
    assert_eq!(started.elapsed(), Duration::from_millis(250));
    assert!(!tasks.is_closed());
}

#[tokio::test(start_paused = true)]
async fn database_probe_sleeper_wakes_and_closes_the_loop_tracker_on_shutdown() {
    let (mut sleeper, shutdown, tasks) = shutdown_sleeper();
    let started = Instant::now();
    let trigger = async {
        sleep(Duration::from_secs(1)).await;
        shutdown.start_shutdown();
    };
    join(sleeper.sleep(Duration::from_secs(3600)), trigger).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(tasks.is_closed());
}

#[tokio::test(start_paused = true)]
async fn database_probe_sleeper_returns_at_once_after_shutdown() {
    let (mut sleeper, shutdown, tasks) = shutdown_sleeper();
    shutdown.start_shutdown();
    let started = Instant::now();
    sleeper.sleep(Duration::from_secs(3600)).await;
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert!(tasks.is_closed());
}

#[tokio::test(start_paused = true)]
async fn database_probe_sleeper_stops_when_the_server_tracker_closes() {
    let (mut sleeper, _shutdown, tasks) = shutdown_sleeper();
    sleeper.server.close();
    let started = Instant::now();
    sleeper.sleep(Duration::from_secs(3600)).await;
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert!(tasks.is_closed());
}
