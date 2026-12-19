#![cfg(test)]

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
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
use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::{
    PromptAsyncCompileRequest, PromptIgnoreFlags, PromptManagementClient,
};
use betterlite_prompts::litellm_agent_resolver::LitellmAgentResolver;
use betterlite_prompts::orchestration::prompt_orchestration::{
    ChatCompletionPromptRequest, PromptManagementBackend,
};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use tokio::task::yield_now;
use tokio::time::advance;
use tokio_util::task::TaskTracker;

use super::generic_api::{self, GenericLookup};
use super::prompt_factory::AgentPrompts;
use super::{CallbackLoggers, CatalogPorts, ResolvedLogger};
use crate::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};

const PAYLOAD: &str = r#"{"id":"chatcmpl-1","trace_id":"trace-1","session_id":"session-1","call_type":"completion","response_cost":0.5,"status":"success","status_fields":{"llm_api_status":"success","guardrail_status":"not_run"},"total_tokens":5,"prompt_tokens":2,"completion_tokens":3,"startTime":1704067200.0,"endTime":1704067201.5,"completionStartTime":1704067200.5,"response_time":1.0,"model_map_information":{},"model":"gpt-4o","api_base":"https://api.openai.com","metadata":{},"saved_cache_cost":0.0,"request_tags":["team-a"],"model_parameters":{},"hidden_params":{},"end_user":"user-1","cache_hit":false,"response":{"id":"chatcmpl-resp","usage":{"total_tokens":5}}}"#;
const WEBHOOK: &str = "callback_settings:\n  my_webhook:\n    callback_type: generic_api\n    endpoint: https://hook/one\n    headers:\n      Authorization: Bearer sk-hook\n";
const DATADOG_ENV: [(&str, &str); 2] = [("DD_API_KEY", "dd-env-key"), ("DD_SITE", "datadoghq.com")];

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
    let ports = CatalogPorts {
        environment: Arc::new(lookup),
        tasks: tasks.clone(),
        shutdown: Arc::clone(&shutdown),
        generic_api: Arc::<RecordingPosts>::clone(&posts),
        datadog: Arc::new(AcceptingDatadog),
        newrelic: Arc::new(AcceptingNewRelic),
        sleeper: Arc::new(SystemSleeper),
        clock: Arc::new(move || f64::from(clock_seconds.load(Ordering::SeqCst))),
    };
    Fixture {
        catalog: CallbackLoggers::with_ports(&config, ports),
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

fn generic(catalog: &CallbackLoggers, name: &str) -> Option<Arc<GenericApiLogger>> {
    match catalog.resolve(name, &BTreeMap::new())? {
        ResolvedLogger::GenericApi(logger) => Some(logger),
        ResolvedLogger::Prometheus(_)
        | ResolvedLogger::Datadog(_)
        | ResolvedLogger::NewRelicMetrics(_)
        | ResolvedLogger::LitellmAgent(_) => panic!("{name} resolves to a generic_api logger"),
    }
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
    for _ in 0_u8..4 {
        yield_now().await;
    }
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
        ..PromptManagementClient::default()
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
