use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::health_probe_policy::Settings as ProbePolicy;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_server::health_shared::probe::{SharedHealthProbe as _, SharedProbeCall};
use betterlite_server::health_status_routes::state::{
    CycleCatalog, HealthCycleState, RandomSource,
};
use betterlite_server_management::health_cycle::ports::{
    ProbeFailure, ProbeRequest, ProbeResponse, ProviderHealth,
};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError};
use tokio::task::yield_now;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::stores::health_probe::DatabaseHealthProbe;
use crate::startup_checks::stores::tests::support::Case;

const COMPLEXITY_ROUTER: &str = r#"{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"leaf"}}}"#;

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

fn recording_provider(failing: Vec<&str>) -> Arc<RecordingProvider> {
    Arc::new(RecordingProvider {
        failing: failing.into_iter().map(str::to_owned).collect(),
        calls: Mutex::new(Vec::new()),
    })
}

fn health_probe(
    case: &Case,
    provider: Arc<RecordingProvider>,
    random: Arc<dyn RandomSource>,
) -> DatabaseHealthProbe {
    DatabaseHealthProbe {
        database: case.handle(),
        cycle: HealthCycleState {
            provider,
            models: Arc::new(ModelCatalog::default()),
            policy: ProbePolicy::default(),
            catalog: None,
            random,
        },
        tasks: TaskTracker::new(),
        deadline_seconds: 5.0_f64,
    }
}

fn deployment_named(model: &str, id: &str) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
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

fn complexity_router_deployment(id: &str) -> DeploymentSpec {
    let params: JsonObject = serde_json::from_str(COMPLEXITY_ROUTER).unwrap();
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
async fn database_ready_answers_healthy_on_a_live_pool() {
    let case = Case::new().await;
    let probe = health_probe(
        &case,
        recording_provider(Vec::new()),
        Arc::new(SeededRandom(7_u64)),
    );
    probe.database_ready().await.unwrap();
    case.close().await;
}

#[tokio::test]
async fn database_ready_answers_unconnected_without_a_pool() {
    let case = Case::new().await;
    let mut probe = health_probe(
        &case,
        recording_provider(Vec::new()),
        Arc::new(SeededRandom(7_u64)),
    );
    probe.database = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    let error = probe.database_ready().await.unwrap_err();
    assert_eq!(error.status_code, 500_u16);
    assert_eq!(
        error.message,
        "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
    case.close().await;
}

#[tokio::test]
async fn database_ready_answers_unhealthy_on_a_closed_pool() {
    let case = Case::new().await;
    let probe = health_probe(
        &case,
        recording_provider(Vec::new()),
        Arc::new(SeededRandom(7_u64)),
    );
    case.store.pool.as_ref().unwrap().close();
    yield_now().await;
    let error = probe.database_ready().await.unwrap_err();
    assert_eq!(error.status_code, 500_u16);
    assert!(!error.message.is_empty());
    case.close().await;
}

#[tokio::test]
async fn database_ready_reports_deadline_when_the_pool_is_exhausted() {
    let case = Case::new().await;
    let mut probe = health_probe(
        &case,
        recording_provider(Vec::new()),
        Arc::new(SeededRandom(7_u64)),
    );
    probe.deadline_seconds = 0.05_f64;
    let held = {
        let pool = case.store.pool.as_ref().unwrap();
        let first = pool.get().await.unwrap();
        let second = pool.get().await.unwrap();
        (first, second)
    };
    let error = probe.database_ready().await.unwrap_err();
    assert_eq!(error.status_code, 500_u16);
    assert_eq!(error.message, "database health did not finish within 0.05s");
    drop(held);
    case.close().await;
}

#[tokio::test]
async fn database_ready_rejects_an_unrepresentable_deadline() {
    let case = Case::new().await;
    let mut probe = health_probe(
        &case,
        recording_provider(Vec::new()),
        Arc::new(SeededRandom(7_u64)),
    );
    probe.deadline_seconds = 1.0e30_f64;
    let held = {
        let pool = case.store.pool.as_ref().unwrap();
        let first = pool.get().await.unwrap();
        let second = pool.get().await.unwrap();
        (first, second)
    };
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
async fn health_probe_evaluates_each_deployment_through_the_provider() {
    let case = Case::new().await;
    let provider = recording_provider(vec!["openai/failing"]);
    let probe = health_probe(&case, Arc::clone(&provider), Arc::new(SeededRandom(7_u64)));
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
    case.close().await;
}

#[tokio::test]
async fn health_probe_uses_the_cycle_catalog_for_strategy_router_verdicts() {
    let case = Case::new().await;
    let provider = recording_provider(Vec::new());
    let mut probe = health_probe(&case, Arc::clone(&provider), Arc::new(SeededRandom(7_u64)));
    probe.cycle.catalog = Some(CycleCatalog {
        handle: Arc::new(CatalogHandle::from_pointee(DeploymentCatalog::default())),
        aliases: Arc::new(AliasMap::new()),
        routing_groups: Arc::new(RoutingGroupIndex::default()),
        inferred_provider: Arc::new(|_: &str| None),
    });
    let models = [complexity_router_deployment("outer-id")];
    let result = probe.probe(probe_call(&models)).await.unwrap();
    assert!(result.healthy_endpoints.is_empty());
    assert_eq!(result.unhealthy_endpoints.len(), 1_usize);
    assert_eq!(
        row_model_id(&result.unhealthy_endpoints[0]),
        Some("outer-id")
    );
    assert!(provider.calls().is_empty());
    case.close().await;
}

#[tokio::test]
async fn health_probe_deduplicates_deployments_by_id() {
    let case = Case::new().await;
    let provider = recording_provider(Vec::new());
    let probe = health_probe(&case, Arc::clone(&provider), Arc::new(SeededRandom(7_u64)));
    let models = [
        deployment_named("openai/gpt-4o-mini", "model-1"),
        deployment_named("openai/gpt-4o-mini", "model-1"),
    ];
    let result = probe.probe(probe_call(&models)).await.unwrap();
    assert_eq!(result.healthy_endpoints.len(), 1_usize);
    assert!(result.unhealthy_endpoints.is_empty());
    assert_eq!(provider.calls().len(), 1_usize);
    case.close().await;
}

#[tokio::test]
async fn health_probe_marks_deployments_unhealthy_when_random_source_fails() {
    let case = Case::new().await;
    let provider = recording_provider(Vec::new());
    let probe = health_probe(&case, Arc::clone(&provider), Arc::new(FailingRandom));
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
    case.close().await;
}
