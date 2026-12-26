#![cfg(test)]

mod logger;
mod model_cost;
pub(crate) mod observer;
mod registration;
mod runtime_install;
mod view;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_core::candidates::CandidateSet;
use betterlite_router::routing_budget_state::event::{CallType, SuccessEvent};
use betterlite_router::routing_budget_state::spend_redis::{
    SpendRead, SpendRedis as _, set_local_spend,
};
use betterlite_router::routing_budgets::{BudgetExceeded, ProviderLookup as _};
use chrono::DateTime;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::task::yield_now;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::{Providers, install};
use crate::cost_estimate_route::deployments::DeploymentSet;
use crate::routes::tests::{empty_config, state_for};
use crate::routing::budget_windows::PeriodParser;
use crate::server::steps::start_limits;
use crate::state::ServerState;

pub(crate) async fn shutdown(tasks: &TaskTracker) {
    tasks.close();
    timeout(Duration::from_secs(2), tasks.wait()).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn routing_budgets_shutdown() {
    let mut config = empty_config();
    let off = state_for(&config);
    let tasks = TaskTracker::new();
    start_limits(&off, &tasks).await;
    assert!(off.routing_budgets.current().is_none());
    config.sections.routing_budgets.enabled = true;
    let state = state_for(&config);
    start_limits(&state, &tasks).await;
    let installed = state.routing_budgets.current().unwrap();
    let runtime = &installed.runtime;
    yield_now().await;
    assert!(!runtime.flushes.is_closed());
    assert!(runtime.increments.cache.redis.is_none());
    shutdown(&tasks).await;
    assert!(runtime.flushes.is_closed());
}

async fn redis_state(fixture: &RedisFixture, source: &str) -> (Arc<ServerState>, TaskTracker) {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("REDIS_URL".to_owned(), fixture.as_ref().to_owned())]),
    }
    .load(source)
    .unwrap();
    let state = state_for(&config);
    let tasks = TaskTracker::new();
    start_limits(&state, &tasks).await;
    let installed = state.routing_budgets.current().unwrap();
    installed.runtime.cancel_sync_task();
    (state, tasks)
}

#[tokio::test]
async fn routing_budgets_spend() {
    let fixture = RedisFixture::start().await.unwrap();
    let (state, tasks) = redis_state(
        &fixture,
        "router_settings:\n  redis_url: os.environ/REDIS_URL\n  provider_budget_config:\n    openai: {budget_limit: 1, time_period: 1d}",
    ).await;
    let installed = state.routing_budgets.current().unwrap();
    let runtime = &installed.runtime;
    let redis = runtime.increments.cache.redis.as_ref().unwrap();
    let key = "provider_spend:openai:1d".to_owned();
    let keys = [key.clone()];
    let policy = installed.filter(None);
    let expected = |amount| SpendRead::Values(BTreeMap::from([(key.clone(), Some(amount))]));
    assert_eq!(
        policy.cache.read_spends(&keys).await,
        expected(Decimal::ZERO)
    );
    let event = SuccessEvent {
        call_type: CallType::Absent,
        response_cost: Decimal::ONE,
        model_id: None,
        custom_llm_provider: Some("openai"),
        tags: &[],
    };
    runtime.log_success(&event).await.unwrap();
    assert_eq!(
        policy.cache.read_spends(&keys).await,
        expected(Decimal::ONE)
    );
    shutdown(&tasks).await;
    assert_eq!(redis.read_spends(&keys).await, expected(Decimal::ONE));
    runtime.increments.cache.memory.lock().unwrap().delete(&key);
    assert_eq!(
        policy.cache.read_spends(&keys).await,
        expected(Decimal::ONE)
    );
}

fn candidate() -> CandidateSet {
    let params = IndexMap::from([("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()))]);
    let row = DeploymentSpec::new(
        "gpt".to_owned(),
        params,
        IndexMap::new(),
        IndexMap::new(),
        || "a".to_owned(),
    )
    .unwrap();
    CandidateSet {
        deployments: vec![row],
    }
}

#[tokio::test]
async fn routing_budgets_failed_batch() {
    let fixture = RedisFixture::start().await.unwrap();
    let (state, tasks) = redis_state(
        &fixture,
        "router_settings: {redis_url: os.environ/REDIS_URL}\nlitellm_settings:\n  tag_budget_config:\n    stale: {max_budget: 1, budget_duration: 1d}\n    missing: {max_budget: 1, budget_duration: 1d}",
    ).await;
    let installed = state.routing_budgets.current().unwrap();
    let runtime = &installed.runtime;
    let cache = runtime.increments.cache.as_ref();
    set_local_spend(cache, "tag_spend:stale:1d", Decimal::TWO).unwrap();
    let policy = installed.filter(None);
    let mut tags = vec!["stale".to_owned()];
    assert!(matches!(
        policy.filter(candidate(), &tags).await,
        Err(BudgetExceeded)
    ));
    tags.push("missing".to_owned());
    assert!(matches!(
        policy.filter(candidate(), &tags).await,
        Err(BudgetExceeded)
    ));
    drop(fixture);
    assert_eq!(
        policy.filter(candidate(), &tags).await.unwrap(),
        candidate()
    );
    shutdown(&tasks).await;
}

#[rstest]
#[case::environment("true", false, "litellm_proxy")]
#[case::global("false", true, "litellm_proxy")]
#[case::direct("false", false, "openai")]
#[tokio::test]
async fn routing_budgets_provider(
    #[case] environment: &str,
    #[case] global: bool,
    #[case] provider: &str,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("USE_LITELLM_PROXY".to_owned(), environment.to_owned())]),
    }
    .load(&format!("litellm_settings: {{use_litellm_proxy: {global}}}\nrouter_settings:\n  provider_budget_config:\n    {provider}: {{budget_limit: 1, time_period: 1mo}}"))
    .unwrap();
    let mut state = state_for(&config);
    let server = Arc::get_mut(&mut state).unwrap();
    Arc::get_mut(&mut server.executor).unwrap().clock = || 1_706_745_600;
    let tasks = TaskTracker::new();
    start_limits(&state, &tasks).await;
    let installed = state.routing_budgets.current().unwrap();
    let runtime = &installed.runtime;
    let snapshot = runtime.windows.load();
    let providers = snapshot.provider.as_ref().unwrap();
    let budget = providers.get(provider).unwrap();
    assert_eq!(
        budget.period.as_ref().unwrap().seconds,
        Duration::from_hours(696)
    );
    let key = format!("provider_spend:{provider}:1mo");
    set_local_spend(runtime.increments.cache.as_ref(), &key, Decimal::ONE).unwrap();
    let policy = installed.filter(None);
    assert!(installed.providers.resolution.registry.exists("helicone"));
    assert!(matches!(
        policy.filter(candidate(), &[]).await,
        Err(BudgetExceeded)
    ));
    shutdown(&tasks).await;
}

#[tokio::test]
async fn routing_budgets_local_provider() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:
  - model_name: group
    model_info: {id: declared}
    litellm_params: {model: first, custom_llm_provider: acme}
router_settings:
  provider_budget_config:
    acme: {budget_limit: 1, time_period: 1d}",
    )
    .unwrap();
    let state = state_for(&config);
    let tasks = TaskTracker::new();
    start_limits(&state, &tasks).await;
    let installed = state.routing_budgets.current().unwrap();
    let cache = installed.runtime.increments.cache.as_ref();
    set_local_spend(cache, "provider_spend:acme:1d", Decimal::ONE).unwrap();
    let mut deployments = DeploymentSet::from_config(&config).unwrap().catalog.models;
    assert_eq!(deployments.len(), 1);
    // A later deployment uses the same prefix without declaring a provider.
    let prefixed = DeploymentSpec::new(
        "group".to_owned(),
        IndexMap::from([("model".to_owned(), Json::Text("acme/second".to_owned()))]),
        IndexMap::new(),
        IndexMap::new(),
        || "prefixed".to_owned(),
    )
    .unwrap();
    deployments.push(prefixed.clone());
    let policy = installed.filter(None);
    let pool = CandidateSet { deployments };
    let kept = policy.filter(pool, &[]).await.unwrap();
    assert_eq!(kept.deployments, [prefixed]);
    shutdown(&tasks).await;
}

#[rstest]
#[case::proxy(
    "openai/gpt-4o",
    "use_litellm_proxy",
    Json::Bool(true),
    "litellm_proxy"
)]
#[case::oauth("other", "custom_llm_provider", Json::Text("chatgpt".to_owned()), "chatgpt")]
#[case::custom("vendor/chat", "use_litellm_proxy", Json::Bool(false), "vendor")]
#[case::endpoint("other", "api_base", Json::Text("https://api.groq.com/openai/v1".to_owned()), "groq")]
#[case::before_inference("*", "api_base", Json::Text("https://api.groq.com/openai/v1".to_owned()), "groq")]
fn routing_budgets_identity(
    #[case] model: &str,
    #[case] key: &str,
    #[case] value: Json,
    #[case] expected: &str,
) {
    let mut providers = Providers::default();
    providers
        .resolution
        .custom_providers
        .insert("vendor".to_owned());
    let mut rows = candidate().deployments;
    let params = &mut rows.first_mut().unwrap().litellm_params;
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    params.insert(
        "api_base".to_owned(),
        Json::Text("https://api.groq.com/openai/v1".to_owned()),
    );
    params.insert(key.to_owned(), value);
    let names = providers.lookup(&rows);
    assert_eq!(names, [Some(expected.to_owned())]);
}

#[test]
fn routing_budgets_duplicate_ids() {
    let providers = Providers::default();
    let direct = candidate().deployments.pop().unwrap();
    let mut endpoint = direct.clone();
    endpoint
        .litellm_params
        .insert("model".to_owned(), Json::Text("other".to_owned()));
    endpoint.litellm_params.insert(
        "api_base".to_owned(),
        Json::Text("https://api.groq.com/openai/v1".to_owned()),
    );
    let mut anonymous = endpoint.clone();
    anonymous.model_info.clear();
    anonymous
        .litellm_params
        .insert("use_litellm_proxy".to_owned(), Json::Bool(true));
    let names = providers.lookup(&[direct, endpoint, anonymous]);
    assert_eq!(
        names,
        [
            Some("openai".to_owned()),
            Some("groq".to_owned()),
            Some("litellm_proxy".to_owned()),
        ]
    );
}

// one budget per tier, so a single success can reach all three windows
const BUDGETS: &str = "model_list:
  - model_name: gpt
    model_info: {id: dep-1}
    litellm_params: {model: openai/gpt-4o, api_key: k, max_budget: 10, budget_duration: 1d}
router_settings:
  provider_budget_config:
    openai: {budget_limit: 10, time_period: 1d}
litellm_settings:
  tag_budget_config:
    team: {max_budget: 10, budget_duration: 1d}";

const PAYLOAD: &str = r#"{
    "id": "chatcmpl-1",
    "trace_id": "trace-1",
    "session_id": "session-1",
    "call_type": "acompletion",
    "response_cost": 2,
    "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "custom_llm_provider": "openai",
    "total_tokens": 5,
    "prompt_tokens": 2,
    "completion_tokens": 3,
    "startTime": 1704067200.0,
    "endTime": 1704067201.0,
    "completionStartTime": 1704067201.0,
    "response_time": 1.0,
    "model_map_information": {},
    "model": "gpt-4o",
    "model_id": "dep-1",
    "api_base": "https://api.openai.com",
    "metadata": {},
    "saved_cache_cost": 0.0,
    "request_tags": ["team", true, "unbudgeted"],
    "model_parameters": {},
    "hidden_params": {}
}"#;

// the clock the memory windows and their expiries read, fixed so a window's TTL is exact
const CLOCK_SECONDS: f64 = 1_000.0_f64;

// the runtime install hands the server, over a config with no Redis
pub(crate) async fn installed_at(source: &str) -> (Arc<ServerState>, TaskTracker) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let state = state_for(&config);
    let tasks = install_local(&state).await;
    (state, tasks)
}

// the install startup runs once the config loads, over the fixed clock and no time zone database
pub(crate) async fn install_local(state: &Arc<ServerState>) -> TaskTracker {
    let tasks = TaskTracker::new();
    let database = TimeZoneDatabase::none();
    let parser = PeriodParser {
        now: DateTime::UNIX_EPOCH,
        timezone: None,
        database: &database,
    };
    install(state, &tasks, parser, Arc::new(|| CLOCK_SECONDS)).await;
    tasks
}

fn payload() -> StandardLoggingPayload {
    serde_json::from_str(PAYLOAD).unwrap()
}

fn event(payload: StandardLoggingPayload) -> Arc<LoggerEvent> {
    Arc::new(LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Null),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    })
}
