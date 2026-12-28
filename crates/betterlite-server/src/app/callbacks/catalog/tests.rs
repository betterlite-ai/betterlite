#![cfg(test)]

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::datadog_logging::logger::DatadogLogger;
use betterlite_logging::datadog_logging::transport::{
    PostRequest as DatadogPost, Transport, TransportFailure, TransportResponse,
};
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::generic_api_logger::generic_logger::error::ApiError;
use betterlite_logging::generic_api_logger::generic_logger::retry::SystemSleeper;
use betterlite_logging::generic_api_logger::generic_logger::transport::{
    PostRequest, PostTransport,
};
use betterlite_logging::generic_api_logger::generic_logger::{ApiEventType, GenericApiLogger};
use betterlite_logging::newrelic_metrics::transport::{
    NewRelicPost, NewRelicSendError, NewRelicTransport,
};
use betterlite_logging::prometheus::budget_gauges::lists::BudgetTableSnapshot;
use betterlite_logging::prometheus::budget_lookups::lookups::{
    BudgetLookupError, BudgetLookups, UserLookupOptions,
};
use betterlite_logging::prometheus::budget_lookups::records::{
    CachedEndUser, KeyRecord, OrgRecord, TeamRecord, UserRecord,
};
use betterlite_logging::prometheus::failure::RequestedModelCatalog as _;
use betterlite_logging::prometheus_rate_limits::RemainingModelGroupUsage as _;
use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::{
    PromptAsyncCompileRequest, PromptIgnoreFlags, PromptManagementClient,
};
use betterlite_models::source::CatalogStore;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_prometheus::input_sequence_length::sequence_length_bucket;
use betterlite_prompts::litellm_agent_resolver::LitellmAgentResolver;
use betterlite_prompts::orchestration::prompt_orchestration::{
    ChatCompletionPromptRequest, PromptManagementBackend as _,
};
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::task::yield_now;
use tokio::time::advance;
use tokio_util::task::TaskTracker;

use super::generic_api::{self, GenericLookup};
use super::prometheus::PrometheusPorts;
use super::prometheus::lookups::SharedBudgetLookups;
use super::prometheus::router::LiveRouterPorts;
use super::prompt_factory::AgentPrompts;
use super::{CallbackLoggers, CatalogPorts, ResolvedLogger};
use crate::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::{
    TEAM_PUBLIC, install_team_deployments, load_config, router_from_config,
};
use crate::router_views::RouterViews;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::end_user_identity::wall_clock;
use crate::state::shared::Shared;

const PAYLOAD: &str = r#"{"id":"chatcmpl-1","trace_id":"trace-1","session_id":"session-1","call_type":"completion","response_cost":0.5,"status":"success","status_fields":{"llm_api_status":"success","guardrail_status":"not_run"},"total_tokens":5,"prompt_tokens":2,"completion_tokens":3,"startTime":1704067200.0,"endTime":1704067201.5,"completionStartTime":1704067200.5,"response_time":1.0,"model_map_information":{},"model":"gpt-4o","api_base":"https://api.openai.com","metadata":{},"saved_cache_cost":0.0,"request_tags":["team-a"],"model_parameters":{},"hidden_params":{},"end_user":"user-1","cache_hit":false,"response":{"id":"chatcmpl-resp","usage":{"total_tokens":5}}}"#;
const WEBHOOK: &str = "callback_settings:\n  my_webhook:\n    callback_type: generic_api\n    endpoint: https://hook/one\n    headers:\n      Authorization: Bearer sk-hook\n";
const DATADOG_ENV: [(&str, &str); 2] = [("DD_API_KEY", "dd-env-key"), ("DD_SITE", "datadoghq.com")];
const LIMITED: &str = "model_list:\n  - model_name: limited\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: sk-test\n      tpm: 100\n      rpm: 10\n";
const NO_DB: &str = "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys";
const TEAM_MISSING: &str =
    "Team doesn't exist in db. Team=team-1. Create team via `/team/new` call.";
const RESET_AT: &str = "2025-01-02T03:04:05Z";
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CACHED_KEY: &str = r#"{"token":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","budget_reset_at":"2025-01-02T03:04:05Z"}"#;
const CACHED_CUSTOMER: &str = r#"{"user_id":"user-1","blocked":false,"spend":2.5,"litellm_budget_table":{"max_budget":10.0}}"#;
const CACHED_TEAM: &str =
    r#"{"team_id":"team-1","max_budget":30.0,"budget_reset_at":"2025-01-02T03:04:05Z"}"#;
const CACHED_ORG: &str = r#"{"organization_id":"org-1","organization_alias":"Org One","budget_id":"b-1","spend":3.5,"created_by":"admin","updated_by":"admin","litellm_budget_table":{"max_budget":50.0}}"#;
const CACHED_USER: &str = r#"{"user_id":"user-1","max_budget":20.0,"user_email":"u@example.com","user_alias":"alias","budget_reset_at":"2025-01-02T03:04:05Z"}"#;

#[derive(Default)]
struct RecordingPosts {
    endpoints: Mutex<Vec<String>>,
}

impl RecordingPosts {
    fn sent(&self) -> Vec<String> {
        self.endpoints.lock().unwrap().clone()
    }
}

#[async_trait]
impl PostTransport for RecordingPosts {
    async fn post(&self, request: PostRequest) -> Result<u16, ApiError> {
        self.endpoints.lock().unwrap().push(request.endpoint);
        Ok(200)
    }
}

struct AcceptingDatadog;

#[async_trait]
impl Transport for AcceptingDatadog {
    async fn post(&self, _request: DatadogPost) -> Result<TransportResponse, TransportFailure> {
        Ok(TransportResponse {
            status: 202,
            body: Vec::new(),
        })
    }
}

struct AcceptingNewRelic;

#[async_trait]
impl NewRelicTransport for AcceptingNewRelic {
    async fn post(&self, _request: NewRelicPost) -> Result<u16, NewRelicSendError> {
        Ok(202)
    }
}

struct NoRequests;

impl InFlightCounter for NoRequests {
    fn in_flight_requests(&self) -> u64 {
        0
    }
}

// LiteLLM's prisma_client is None, so nothing past the cache is read
struct NoDatabase;

fn not_read() -> BudgetLookupError {
    BudgetLookupError {
        message: "the fixture reads no database".to_owned(),
    }
}

#[async_trait]
impl BudgetLookups for NoDatabase {
    fn database_configured(&self) -> bool {
        false
    }

    async fn team_info(&self, _team_id: &str) -> Result<TeamRecord, BudgetLookupError> {
        Err(not_read())
    }

    async fn org_info(
        &self,
        _org_id: &str,
        _include_budget_table: bool,
    ) -> Result<Option<OrgRecord>, BudgetLookupError> {
        Ok(None)
    }

    async fn key_info(
        &self,
        _hashed_token: &str,
        _check_cache_only: bool,
    ) -> Result<KeyRecord, BudgetLookupError> {
        Err(not_read())
    }

    async fn user_info(
        &self,
        _user_id: &str,
        _options: UserLookupOptions,
    ) -> Result<Option<UserRecord>, BudgetLookupError> {
        Ok(None)
    }

    async fn cached_customer(
        &self,
        _end_user_id: &str,
    ) -> Result<Option<CachedEndUser>, BudgetLookupError> {
        Ok(None)
    }

    async fn default_customer_budget(
        &self,
        _budget_id: &str,
    ) -> Result<Option<BudgetTableSnapshot>, BudgetLookupError> {
        Ok(None)
    }
}

// a fresh registry, an empty router slot and no database
fn unwired_prometheus(lookup: &BTreeMap<String, String>) -> PrometheusPorts {
    let memory = LocalMemoryOps::new(1024, wall_clock()).unwrap();
    let settings = DualCacheSettings::from_environment(lookup);
    PrometheusPorts {
        registry: Arc::new(CollectorRegistry::default()),
        router: Arc::new(LiveRouterPorts {
            views: Arc::new(RouterViews {
                handle: Arc::new(RouterHandle::new(None)),
            }),
            counters: Arc::new(DualCache::new(Arc::new(memory), None, settings)),
        }),
        budget: Arc::new(NoDatabase),
        model_cost: Arc::new(CatalogStore::bundled()),
    }
}

struct Fixture {
    catalog: CallbackLoggers,
    posts: Arc<RecordingPosts>,
    seconds: Arc<AtomicU32>,
    shutdown: Arc<ShutdownState>,
    tasks: TaskTracker,
}

fn fixture(source: &str, environment: &[(&str, &str)]) -> Fixture {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(source)
    .unwrap();
    let posts = Arc::new(RecordingPosts::default());
    let seconds = Arc::new(AtomicU32::new(0));
    let shutdown = Arc::new(ShutdownState::new(Arc::new(NoRequests), Duration::ZERO));
    let tasks = TaskTracker::new();
    let clock_seconds = Arc::clone(&seconds);
    let prometheus = unwired_prometheus(&lookup);
    let catalog_ports = CatalogPorts {
        environment: Arc::new(lookup),
        tasks: tasks.clone(),
        shutdown: Arc::clone(&shutdown),
        generic_api: Arc::<RecordingPosts>::clone(&posts),
        datadog: Arc::new(AcceptingDatadog),
        newrelic: Arc::new(AcceptingNewRelic),
        sleeper: Arc::new(SystemSleeper),
        clock: Arc::new(move || f64::from(clock_seconds.load(Ordering::SeqCst))),
        prometheus,
    };
    Fixture {
        catalog: CallbackLoggers::with_ports(&config, catalog_ports),
        posts,
        seconds,
        shutdown,
        tasks,
    }
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn payload() -> StandardLoggingPayload {
    serde_json::from_str(PAYLOAD).unwrap()
}

fn datadog(catalog: &CallbackLoggers, pairs: &[(&str, &str)]) -> Option<Arc<DatadogLogger>> {
    match catalog.resolve("datadog", &params(pairs))? {
        ResolvedLogger::Datadog(logger) => Some(logger),
        ResolvedLogger::Prometheus(_)
        | ResolvedLogger::NewRelicMetrics(_)
        | ResolvedLogger::LitellmAgent(_)
        | ResolvedLogger::GenericApi(_) => panic!("datadog resolves to a Datadog logger"),
    }
}

// another logger type for the name reads as no generic_api logger
fn generic(catalog: &CallbackLoggers, name: &str) -> Option<Arc<GenericApiLogger>> {
    let Some(ResolvedLogger::GenericApi(logger)) = catalog.resolve(name, &BTreeMap::new()) else {
        return None;
    };
    Some(logger)
}

#[tokio::test]
async fn datadog_team_logger_is_reused_for_the_same_credentials() {
    let fixture = fixture("", &[]);
    let team = [("dd_api_key", "team-key"), ("dd_site", "us5.datadoghq.com")];
    let first = datadog(&fixture.catalog, &team).unwrap();
    let again = datadog(&fixture.catalog, &team).unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(
        first.settings.intake_url,
        "https://http-intake.logs.us5.datadoghq.com/api/v2/logs"
    );
    let other = [
        ("dd_api_key", "other-key"),
        ("dd_site", "us5.datadoghq.com"),
    ];
    let different = datadog(&fixture.catalog, &other).unwrap();
    assert!(!Arc::ptr_eq(&first, &different));
}

#[rstest]
#[case::api_key(&[("dd_api_key", "team-key")])]
#[case::site(&[("dd_site", "us5.datadoghq.com"), ("dd_api_key", "")])]
#[case::agent_host(&[("dd_agent_host", "agent.local")])]
#[tokio::test]
async fn datadog_any_truthy_team_credential_picks_a_team_logger(#[case] team: &[(&str, &str)]) {
    let fixture = fixture("", &DATADOG_ENV);
    let global = datadog(&fixture.catalog, &[]).unwrap();
    let scoped = datadog(&fixture.catalog, team).unwrap();
    assert!(!Arc::ptr_eq(&global, &scoped));
}

#[rstest]
#[case::no_params(&[])]
#[case::empty_site(&[("dd_site", "")])]
#[case::every_credential_empty(&[("dd_api_key", ""), ("dd_site", ""), ("dd_agent_host", "")])]
#[case::only_a_port(&[("dd_agent_port", "8126")])]
#[tokio::test]
async fn datadog_without_truthy_team_credentials_returns_the_global_logger(
    #[case] given: &[(&str, &str)],
) {
    let fixture = fixture("", &DATADOG_ENV);
    let global = datadog(&fixture.catalog, &[]).unwrap();
    let resolved = datadog(&fixture.catalog, given).unwrap();
    assert!(Arc::ptr_eq(&global, &resolved));
    assert_eq!(
        resolved.settings.intake_url,
        "https://http-intake.logs.datadoghq.com/api/v2/logs"
    );
}

#[tokio::test]
async fn datadog_global_logger_without_credentials_gives_none() {
    let fixture = fixture("", &[]);
    assert!(
        fixture
            .catalog
            .resolve("datadog", &BTreeMap::new())
            .is_none()
    );
}

#[tokio::test]
async fn datadog_eviction_stops_the_evicted_logger_once() {
    let fixture = fixture("", &[]);
    let team = [("dd_api_key", "team-key"), ("dd_site", "datadoghq.com")];
    let first = datadog(&fixture.catalog, &team).unwrap();
    fixture.seconds.store(3601, Ordering::SeqCst);
    let fresh = datadog(&fixture.catalog, &team).unwrap();
    settle().await;
    assert!(!Arc::ptr_eq(&first, &fresh));
    assert!(first.stopped.is_cancelled());
    assert!(!fresh.stopped.is_cancelled());
    let again = datadog(&fixture.catalog, &team).unwrap();
    assert!(Arc::ptr_eq(&fresh, &again));
    assert!(!again.stopped.is_cancelled());
}

#[tokio::test]
async fn datadog_logger_inside_its_ttl_is_not_evicted() {
    let fixture = fixture("", &[]);
    let team = [("dd_api_key", "team-key"), ("dd_site", "datadoghq.com")];
    let first = datadog(&fixture.catalog, &team).unwrap();
    fixture.seconds.store(3600, Ordering::SeqCst);
    let again = datadog(&fixture.catalog, &team).unwrap();
    yield_now().await;
    assert!(Arc::ptr_eq(&first, &again));
    assert!(!first.stopped.is_cancelled());
}

#[tokio::test]
async fn newrelic_with_a_key_returns_the_cached_metrics_logger() {
    let fixture = fixture("", &[]);
    let team = params(&[("newrelic_api_key", "nr-key")]);
    let Some(ResolvedLogger::NewRelicMetrics(first)) = fixture.catalog.resolve("newrelic", &team)
    else {
        panic!("a team key resolves to the metrics logger");
    };
    let Some(ResolvedLogger::NewRelicMetrics(again)) = fixture.catalog.resolve("newrelic", &team)
    else {
        panic!("a team key resolves to the metrics logger");
    };
    assert!(Arc::ptr_eq(&first, &again));
}

#[rstest]
#[case::no_key(&[])]
#[case::empty_key(&[("newrelic_api_key", "")])]
#[case::region_only(&[("newrelic_region", "eu")])]
#[tokio::test]
async fn newrelic_without_a_team_key_gives_none(#[case] given: &[(&str, &str)]) {
    let fixture = fixture("", &[]);
    assert!(
        fixture
            .catalog
            .resolve("newrelic", &params(given))
            .is_none()
    );
}

#[tokio::test]
async fn newrelic_eviction_stops_the_evicted_logger() {
    let fixture = fixture("", &[]);
    let team = params(&[("newrelic_api_key", "nr-key")]);
    let Some(ResolvedLogger::NewRelicMetrics(first)) = fixture.catalog.resolve("newrelic", &team)
    else {
        panic!("a team key resolves to the metrics logger");
    };
    let before = fixture.tasks.len();
    fixture.seconds.store(3601, Ordering::SeqCst);
    let Some(ResolvedLogger::NewRelicMetrics(fresh)) = fixture.catalog.resolve("newrelic", &team)
    else {
        panic!("a team key resolves to the metrics logger");
    };
    assert!(!Arc::ptr_eq(&first, &fresh));
    // the stopped logger schedules its drain and the fresh one starts its flush loop
    assert_eq!(fixture.tasks.len(), before.saturating_add(2));
}

#[tokio::test]
async fn litellm_agent_resolves_to_one_resolver() {
    let fixture = fixture("", &[]);
    let Some(ResolvedLogger::LitellmAgent(first)) =
        fixture.catalog.resolve("litellm_agent", &BTreeMap::new())
    else {
        panic!("litellm_agent resolves to the resolver");
    };
    let Some(ResolvedLogger::LitellmAgent(again)) =
        fixture.catalog.resolve("litellm_agent", &BTreeMap::new())
    else {
        panic!("litellm_agent resolves to the resolver");
    };
    assert!(Arc::ptr_eq(&first, &again));
}

// the in-memory lifespan values: no database and no router installed yet
fn lifespan(source: &str) -> (Config, Shared) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let values = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    (config, values)
}

fn cache_json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn prometheus_resolves_to_one_shared_hooks_value() {
    let fixture = fixture("", &[]);
    let Some(ResolvedLogger::Prometheus(first)) =
        fixture.catalog.resolve("prometheus", &BTreeMap::new())
    else {
        panic!("prometheus resolves to the hooks");
    };
    let Some(ResolvedLogger::Prometheus(again)) =
        fixture.catalog.resolve("prometheus", &BTreeMap::new())
    else {
        panic!("prometheus resolves to the hooks");
    };
    assert!(Arc::ptr_eq(&first, &again));
}

#[rstest]
#[case::flag_on(
    "litellm_settings:\n  prometheus_emit_input_sequence_length_label: true\n",
    true
)]
#[case::flag_off(
    "litellm_settings:\n  prometheus_emit_input_sequence_length_label: false\n",
    false
)]
#[case::default("", false)]
#[tokio::test]
async fn prometheus_input_sequence_length_label_follows_the_config(
    #[case] source: &str,
    #[case] expected: bool,
) {
    let fixture = fixture(source, &[]);
    let Some(ResolvedLogger::Prometheus(hooks)) =
        fixture.catalog.resolve("prometheus", &BTreeMap::new())
    else {
        panic!("prometheus resolves to the hooks");
    };
    let event = LoggerEvent {
        payload: Arc::new(payload()),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    };
    hooks
        .async_log_success_event(Arc::new(event))
        .await
        .unwrap();
    let registry = &fixture.catalog.ports.prometheus.registry;
    let latency = registry
        .get("litellm_request_total_latency_metric")
        .unwrap();
    let names = &latency.description.label_names;
    let position = names
        .iter()
        .position(|label| label == "input_sequence_length");
    let carried: Vec<Option<String>> = latency
        .series_in_use_order()
        .into_iter()
        .map(|(values, _sample)| {
            let index = position?;
            values.get(index).cloned()
        })
        .collect();
    let bucket = expected.then(|| sequence_length_bucket(Some(2)).to_owned());
    assert_eq!(carried, [bucket]);
    // a deviation: no section reads prometheus_emit_stream_label, so the stream label stays off
    let total = registry.get("litellm_proxy_total_requests_metric").unwrap();
    assert!(
        !total
            .description
            .label_names
            .iter()
            .any(|label| label == "stream")
    );
}

#[tokio::test]
async fn prometheus_router_ports_read_the_router_installed_after_startup() {
    let (config, values) = lifespan("");
    let catalog = CallbackLoggers::new(&config, &values);
    let ports = &catalog.ports.prometheus.router;
    assert!(!ports.is_recognized_model("chat"));
    assert!(!ports.is_team_public_model(TEAM_PUBLIC));
    assert!(!ports.matches_pattern_route("wild-gpt"));
    let before = ports.get_remaining_model_group_usage("chat").await.unwrap();
    assert!(before.is_empty());
    let handle = &values.router_views.handle;
    assert!(handle.install(router_from_config(&load_config(), false)));
    install_team_deployments(&handle.get().unwrap());
    assert!(ports.is_recognized_model("chat"));
    assert!(!ports.is_recognized_model("not-a-group"));
    assert!(ports.is_team_public_model(TEAM_PUBLIC));
    assert!(!ports.is_team_public_model("chat"));
    assert!(ports.matches_pattern_route("wild-gpt"));
    assert!(!ports.matches_pattern_route("plain-gpt"));
}

#[tokio::test]
async fn prometheus_router_usage_reports_the_group_limits() {
    let (config, values) = lifespan(LIMITED);
    let catalog = CallbackLoggers::new(&config, &values);
    let ports = &catalog.ports.prometheus.router;
    let router = router_from_config(&config, false);
    assert!(values.router_views.handle.install(router));
    let usage = ports.get_remaining_model_group_usage("limited").await;
    let expected = BTreeMap::from([
        ("x-ratelimit-limit-requests".to_owned(), 10_i64),
        ("x-ratelimit-limit-tokens".to_owned(), 100_i64),
        ("x-ratelimit-remaining-requests".to_owned(), 10_i64),
        ("x-ratelimit-remaining-tokens".to_owned(), 100_i64),
    ]);
    assert_eq!(usage.unwrap(), expected);
    let unknown = ports.get_remaining_model_group_usage("missing").await;
    assert!(unknown.unwrap().is_empty());
}

#[tokio::test]
async fn budget_lookups_without_a_database() {
    let (config, values) = lifespan("");
    let lookups = SharedBudgetLookups::new(&config, &values);
    assert!(!lookups.database_configured());
    let key = lookups.key_info(TOKEN, true).await.unwrap_err();
    assert_eq!(key.message, NO_DB);
    let team = lookups.team_info("team-1").await.unwrap_err();
    assert_eq!(team.message, NO_DB);
    let org = lookups.org_info("org-1", true).await.unwrap_err();
    assert_eq!(org.message, NO_DB);
    let budget = lookups.default_customer_budget("budget-1").await;
    assert_eq!(budget.unwrap(), None);
}

#[tokio::test]
async fn budget_lookups_read_the_key_and_customer_from_the_cache() {
    let (config, mut values) = lifespan("");
    values.db = Some(Arc::new(PostgresStore { pool: None }));
    let lookups = SharedBudgetLookups::new(&config, &values);
    assert!(lookups.database_configured());
    let missing = lookups.key_info(TOKEN, true).await.unwrap_err();
    assert_eq!(
        missing.message,
        "Key doesn't exist in cache + check_cache_only=True. key=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef."
    );
    let cache = &values.auth_cache;
    let options = WriteOptions::default();
    cache
        .set(Some(TOKEN), &cache_json(CACHED_KEY), options)
        .unwrap();
    let found = lookups.key_info(TOKEN, true).await.unwrap();
    let reset_at: DateTime<Utc> = RESET_AT.parse().unwrap();
    assert_eq!(found.budget_reset_at, Some(reset_at));
    assert_eq!(lookups.cached_customer("user-1").await.unwrap(), None);
    let customer = cache_json(CACHED_CUSTOMER);
    cache
        .set(Some("end_user_id:user-1"), &customer, options)
        .unwrap();
    let expected = CachedEndUser {
        spend: Decimal::new(25, 1),
        litellm_budget_table: Some(BudgetTableSnapshot {
            max_budget: Some(Decimal::new(10, 0)),
            budget_reset_at: None,
        }),
    };
    let cached = lookups.cached_customer("user-1").await;
    assert_eq!(cached.unwrap(), Some(expected));
}

#[tokio::test]
async fn budget_lookups_read_the_user_from_the_cache_and_fail_past_it() {
    let (config, mut values) = lifespan("");
    values.db = Some(Arc::new(PostgresStore { pool: None }));
    let lookups = SharedBudgetLookups::new(&config, &values);
    let user = cache_json(CACHED_USER);
    let options = WriteOptions::default();
    values
        .auth_cache
        .set(Some("user-1"), &user, options)
        .unwrap();
    let from_cache = UserLookupOptions {
        user_id_upsert: false,
        check_db_only: false,
    };
    let expected = UserRecord {
        budget_reset_at: Some(RESET_AT.parse().unwrap()),
        max_budget: Some(Decimal::new(20, 0)),
        user_email: Some("u@example.com".to_owned()),
        user_alias: Some("alias".to_owned()),
    };
    let found = lookups.user_info("user-1", from_cache).await;
    assert_eq!(found.unwrap(), Some(expected));
    let from_database = UserLookupOptions {
        user_id_upsert: false,
        check_db_only: true,
    };
    let database_error = lookups
        .user_info("user-1", from_database)
        .await
        .unwrap_err();
    assert!(!database_error.message.is_empty());
    let team = lookups.team_info("team-1").await.unwrap_err();
    assert_eq!(team.message, TEAM_MISSING);
    let org = lookups.org_info("org-1", false).await.unwrap_err();
    assert!(!org.message.is_empty());
    let budget = lookups
        .default_customer_budget("budget-1")
        .await
        .unwrap_err();
    assert!(!budget.message.is_empty());
}

#[tokio::test]
async fn budget_lookups_read_the_team_and_org_from_the_cache() {
    let (config, mut values) = lifespan("");
    values.db = Some(Arc::new(PostgresStore { pool: None }));
    let lookups = SharedBudgetLookups::new(&config, &values);
    let cache = &values.auth_cache;
    let options = WriteOptions::default();
    let team = cache_json(CACHED_TEAM);
    cache.set(Some("team_id:team-1"), &team, options).unwrap();
    let expected_team = TeamRecord {
        budget_reset_at: Some(RESET_AT.parse().unwrap()),
        max_budget: Some(Decimal::new(30, 0)),
    };
    assert_eq!(lookups.team_info("team-1").await.unwrap(), expected_team);
    let org = cache_json(CACHED_ORG);
    cache
        .set(Some("org_id:org-1:with_budget"), &org, options)
        .unwrap();
    let expected_org = OrgRecord {
        spend: Some(Decimal::new(35, 1)),
        organization_alias: Some("Org One".to_owned()),
        litellm_budget_table: Some(BudgetTableSnapshot {
            max_budget: Some(Decimal::new(50, 0)),
            budget_reset_at: None,
        }),
    };
    let found = lookups.org_info("org-1", true).await;
    assert_eq!(found.unwrap(), Some(expected_org));
}

#[rstest]
#[case::langfuse("langfuse")]
#[case::not_a_callback("not_a_callback")]
#[tokio::test]
async fn a_name_without_an_arm_gives_none(#[case] name: &str) {
    let fixture = fixture("", &[]);
    assert!(fixture.catalog.resolve(name, &BTreeMap::new()).is_none());
}

#[rstest]
#[case::strips_the_prefix(false, "gpt-4o")]
#[case::ignores_the_prompt_manager_model(true, "litellm_agent/gpt-4o")]
#[tokio::test]
async fn agent_prompts_forward_to_the_resolver(#[case] ignore_model: bool, #[case] model: &str) {
    let prompts = AgentPrompts::<fmt::Error> {
        resolver: Arc::new(LitellmAgentResolver),
        errors: PhantomData,
    };
    let dynamic = Json::Object(IndexMap::new());
    let mut non_default = IndexMap::new();
    non_default.insert("temperature".to_owned(), Json::Bool(true));
    let request = ChatCompletionPromptRequest {
        model: "litellm_agent/gpt-4o",
        messages: vec![Json::Text("hi".to_owned())],
        non_default_params: non_default.clone(),
        prompt_id: Some("prompt-1"),
        prompt_variables: None,
        dynamic_callback_params: &dynamic,
        prompt_spec: None,
        prompt_label: None,
        prompt_version: None,
        ignore_flags: PromptIgnoreFlags {
            model: ignore_model,
            optional_params: false,
        },
    };
    let resolved = prompts.async_completion_prompt(request).await.unwrap();
    assert_eq!(resolved.model, model);
    assert_eq!(resolved.messages, vec![Json::Text("hi".to_owned())]);
    assert_eq!(resolved.non_default_params, non_default);
    assert_eq!(prompts.integration_name(), "litellm_agent");
    assert!(!prompts.should_run(Some("prompt-1"), None, &dynamic));
}

#[tokio::test]
async fn agent_prompts_compile_keeps_only_the_prompt_id() {
    let prompts = AgentPrompts::<fmt::Error> {
        resolver: Arc::new(LitellmAgentResolver),
        errors: PhantomData,
    };
    let dynamic = Json::Object(IndexMap::new());
    let request = PromptAsyncCompileRequest {
        prompt_id: Some("prompt-1"),
        prompt_variables: None,
        dynamic_callback_params: &dynamic,
        prompt_spec: None,
        prompt_label: None,
        prompt_version: None,
    };
    let client = prompts.compile_template(&request).await.unwrap();
    let expected = PromptManagementClient {
        prompt_id: Some("prompt-1".to_owned()),
        prompt_template: Vec::new(),
        prompt_template_model: None,
        prompt_optional_params: None,
        completed_messages: None,
    };
    assert_eq!(client, expected);
}

#[tokio::test]
async fn callback_settings_generic_api_name_builds_once() {
    let fixture = fixture(WEBHOOK, &[]);
    let first = generic(&fixture.catalog, "my_webhook").unwrap();
    let again = generic(&fixture.catalog, "my_webhook").unwrap();
    assert!(Arc::ptr_eq(&first, &again));
}

#[rstest]
#[case::endpoint("endpoint")]
#[case::headers("headers")]
#[case::event_types("event_types")]
#[case::log_format("log_format")]
#[case::max_retries("max_retries")]
#[case::retry_delay("retry_delay")]
#[case::timeout("timeout")]
#[tokio::test]
async fn callback_settings_generic_api_rebuilds_on_a_changed_value(#[case] changed: &str) {
    let fixture = fixture(WEBHOOK, &[]);
    let first = generic(&fixture.catalog, "my_webhook").unwrap();
    let mut entry = fixture
        .catalog
        .generic_entries
        .get("my_webhook")
        .cloned()
        .unwrap();
    match changed {
        "endpoint" => entry.endpoint = Some(SecretString::from("https://hook/two")),
        "headers" => {
            entry.headers = Some(IndexMap::from([(
                "Authorization".to_owned(),
                SecretString::from("Bearer sk-other"),
            )]));
        }
        "event_types" => entry.event_types = Some(vec!["llm_api_failure".to_owned()]),
        "log_format" => entry.log_format = Some("ndjson".to_owned()),
        "max_retries" => entry.max_retries = 2,
        "retry_delay" => entry.retry_delay = 0.5_f64,
        _ => entry.timeout = Some(Duration::from_secs(3)),
    }
    let GenericLookup::Handled(Some(rebuilt)) =
        generic_api::configured(&fixture.catalog, "my_webhook", &entry)
    else {
        panic!("a complete entry builds a logger");
    };
    assert!(!Arc::ptr_eq(&first, &rebuilt));
    let current = generic(&fixture.catalog, "my_webhook");
    assert!(current.is_some_and(|logger| !Arc::ptr_eq(&first, &logger)));
}

#[rstest]
#[case::missing_headers(
    "callback_settings:\n  my_webhook:\n    callback_type: generic_api\n    endpoint: https://hook\n"
)]
#[case::missing_endpoint(
    "callback_settings:\n  my_webhook:\n    callback_type: generic_api\n    headers:\n      Authorization: Bearer sk-hook\n"
)]
#[case::bad_log_format(
    "callback_settings:\n  my_webhook:\n    callback_type: generic_api\n    endpoint: https://hook\n    log_format: xml\n    headers:\n      Authorization: Bearer sk-hook\n"
)]
#[tokio::test]
async fn incomplete_generic_api_entry_gives_none(#[case] source: &str) {
    let fixture = fixture(source, &[]);
    assert!(
        fixture
            .catalog
            .resolve("my_webhook", &BTreeMap::new())
            .is_none()
    );
}

#[tokio::test]
async fn skipped_generic_api_entry_falls_through_to_the_named_arm() {
    let source = "callback_settings:\n  datadog:\n    callback_type: generic_api\n    endpoint: https://hook\n";
    let fixture = fixture(source, &DATADOG_ENV);
    assert!(datadog(&fixture.catalog, &[]).is_some());
}

#[tokio::test]
async fn generic_api_entry_runs_before_the_named_arms() {
    let source = "callback_settings:\n  prometheus:\n    callback_type: generic_api\n    endpoint: https://hook\n    headers:\n      Authorization: Bearer sk-hook\n";
    let fixture = fixture(source, &[]);
    assert!(generic(&fixture.catalog, "prometheus").is_some());
}

#[tokio::test]
async fn rubrik_builds_once_from_the_compatible_json() {
    let environment = [
        ("RUBRIK_WEBHOOK_URL", "https://rubrik/hook"),
        ("RUBRIK_API_KEY", "rk-1"),
    ];
    let fixture = fixture("", &environment);
    let first = generic(&fixture.catalog, "rubrik").unwrap();
    let again = generic(&fixture.catalog, "rubrik").unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    first.record(ApiEventType::Success, &payload()).await;
    first.send_batch().await;
    assert_eq!(fixture.posts.sent(), ["https://rubrik/hook"]);
}

#[tokio::test]
async fn compatible_name_without_an_endpoint_gives_none() {
    let fixture = fixture("", &[]);
    assert!(
        fixture
            .catalog
            .resolve("rubrik", &BTreeMap::new())
            .is_none()
    );
}

#[tokio::test]
async fn bare_generic_api_reads_the_environment_endpoint() {
    let fixture = fixture("", &[("GENERIC_LOGGER_ENDPOINT", "https://generic/env")]);
    let first = generic(&fixture.catalog, "generic_api").unwrap();
    let again = generic(&fixture.catalog, "generic_api").unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    first.record(ApiEventType::Success, &payload()).await;
    first.send_batch().await;
    assert_eq!(fixture.posts.sent(), ["https://generic/env"]);
}

#[tokio::test]
async fn bare_generic_api_without_an_endpoint_gives_none() {
    let fixture = fixture("", &[]);
    assert!(
        fixture
            .catalog
            .resolve("generic_api", &BTreeMap::new())
            .is_none()
    );
}

async fn settle() {
    for _ in 0_u8..4 {
        yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn generic_api_logger_flushes_every_five_seconds() {
    let fixture = fixture(WEBHOOK, &[]);
    let logger = generic(&fixture.catalog, "my_webhook").unwrap();
    yield_now().await;
    logger.record(ApiEventType::Success, &payload()).await;
    advance(Duration::from_millis(4999)).await;
    settle().await;
    assert!(fixture.posts.sent().is_empty());
    advance(Duration::from_millis(1)).await;
    settle().await;
    assert_eq!(fixture.posts.sent().len(), 1);
    logger.record(ApiEventType::Success, &payload()).await;
    advance(Duration::from_secs(5)).await;
    settle().await;
    assert_eq!(
        fixture.posts.sent(),
        ["https://hook/one", "https://hook/one"]
    );
}

#[tokio::test(start_paused = true)]
async fn replaced_logger_flushes_once_and_its_timer_stops() {
    let fixture = fixture(WEBHOOK, &[]);
    let first = generic(&fixture.catalog, "my_webhook").unwrap();
    yield_now().await;
    let timers = fixture.tasks.len();
    first.record(ApiEventType::Success, &payload()).await;
    let mut entry = fixture
        .catalog
        .generic_entries
        .get("my_webhook")
        .cloned()
        .unwrap();
    entry.endpoint = Some(SecretString::from("https://hook/two"));
    let GenericLookup::Handled(Some(_replacement)) =
        generic_api::configured(&fixture.catalog, "my_webhook", &entry)
    else {
        panic!("a complete entry builds a logger");
    };
    settle().await;
    assert_eq!(fixture.posts.sent(), ["https://hook/one"]);
    assert_eq!(fixture.tasks.len(), timers);
    first.record(ApiEventType::Success, &payload()).await;
    advance(Duration::from_secs(10)).await;
    settle().await;
    assert_eq!(fixture.posts.sent(), ["https://hook/one"]);
}

#[tokio::test(start_paused = true)]
async fn generic_api_timer_ends_after_shutdown_starts() {
    let fixture = fixture(WEBHOOK, &[]);
    let logger = generic(&fixture.catalog, "my_webhook").unwrap();
    yield_now().await;
    assert_eq!(fixture.tasks.len(), 1);
    fixture.shutdown.start_shutdown();
    logger.record(ApiEventType::Success, &payload()).await;
    advance(Duration::from_secs(5)).await;
    settle().await;
    assert_eq!(fixture.posts.sent().len(), 1);
    assert_eq!(fixture.tasks.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn generic_api_timer_keeps_running_before_shutdown() {
    let fixture = fixture(WEBHOOK, &[]);
    let _logger = generic(&fixture.catalog, "my_webhook").unwrap();
    yield_now().await;
    advance(Duration::from_secs(5)).await;
    settle().await;
    assert_eq!(fixture.tasks.len(), 1);
}
