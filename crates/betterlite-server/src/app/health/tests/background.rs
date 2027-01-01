use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::FutureExt as _;
use rstest::rstest;
use serde::Deserialize;
use serde_json::Number;
use tokio::task::yield_now;
use tokio::time::{Instant, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::Level;

use crate::app::health::probes::probe_reply;
use crate::app::health::{mount, shared_manager, start};
use crate::app::inference::router_calls::text_executors::Output;
use crate::budget_services::tests::support::redis_cache;
use crate::health_cycle::ports::ProbeRequest;
use crate::health_readiness::tests::support::capture_logs;
use crate::health_shared::database_probe::tests::install_deployments;
use crate::health_status_routes::state::HealthResultsSource as _;
use crate::routes::tests::{CatalogDatabase, empty_config, state_for, state_from};
use crate::server::inputs::StartupOutputs;
use crate::state::ServerState;
use crate::state::health::background_probe;

mod diagnostics;

const CHAT: &str = r#"{"id":"chatcmpl-health","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
const DENIED: &str = r#"{"error":{"message":"provider refused this health key","type":"invalid_request_error","code":"invalid_api_key"}}"#;
const EMBEDDING: &str = r#"{"object":"list","data":[{"index":0,"object":"embedding","embedding":[1,2]}],"model":"text-embedding-3-small","usage":{"prompt_tokens":3,"total_tokens":3}}"#;
const TEXT: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"gpt-3.5-turbo-instruct","choices":[{"text":"ok","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const LIMIT: Duration = Duration::from_secs(15);
const OPENAI_KEY: &str = "OPENAI_API_KEY";

fn provider(status: &str, body: &str) -> Serving {
    let headers = [
        ("content-type", "application/json"),
        ("x-ratelimit-remaining-requests", "17"),
        ("x-ratelimit-remaining-tokens", "111"),
        ("x-ms-region", "east"),
    ];
    serve(reply(status, &headers, body), Duration::ZERO).unwrap()
}

fn config(settings: &str, rows: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  {settings}\nmodel_list:\n{rows}"
    ))
    .unwrap()
}

fn chat_row<Answered>(upstream: &Serving<Answered>, id: &str) -> String {
    format!(
        "  - model_name: shared\n    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{}/v1', api_key: key-{id}}}\n    model_info: {{id: {id}, mode: chat}}\n",
        upstream.address
    )
}

async fn published(state: &ServerState, count: usize) {
    timeout(LIMIT, async {
        loop {
            let results = state.health.results.snapshot();
            if results
                .healthy_count
                .saturating_add(results.unhealthy_count)
                == count
            {
                break;
            }
            yield_now().await;
        }
    })
    .await
    .expect("the background cycle publishes the deployment results");
}

async fn stop(state: &ServerState) {
    let task = state.health.background.get().unwrap().clone();
    if !state.shared.shutdown.is_shutting_down() {
        assert!(task.clone().now_or_never().is_none());
    }
    state.shared.shutdown.start_shutdown();
    timeout(Duration::from_secs(3), task)
        .await
        .expect("shutdown interrupts the interval")
        .expect("the background loop returns successfully");
}

#[derive(Deserialize)]
struct Report {
    healthy_count: usize,
    unhealthy_count: usize,
    healthy_endpoints: Vec<JsonObject>,
    unhealthy_endpoints: Vec<JsonObject>,
}

async fn get_health(app: Router) -> Report {
    let mut request = Request::get("/health").body(Body::empty()).unwrap();
    request.extensions_mut().insert(master_caller());
    let response = timeout(LIMIT, app.oneshot(request)).await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 32768_usize).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

struct Upstreams {
    chat: Serving,
    denied: Serving,
    embedding: Serving,
    completion: Serving,
}

impl Upstreams {
    fn rows(&self) -> String {
        let first = chat_row(&self.chat, "good");
        let second = chat_row(&self.denied, "bad");
        format!(
            "{first}{second}  - model_name: vector
    litellm_params: {{model: openai/text-embedding-3-small, api_base: 'http://{}/v1', api_key: key-vector}}
    model_info: {{id: vector, mode: embedding, health_check_params: {{dimensions: 2}}}}
  - model_name: writer
    litellm_params: {{model: openai/gpt-3.5-turbo-instruct, api_base: 'http://{}/v1', api_key: key-text}}
    model_info: {{id: text, mode: completion, health_check_max_tokens: 7, health_check_params: {{min_tokens: 2}}}}
",
            self.embedding.address, self.completion.address
        )
    }

    fn assert_calls(self) {
        let chat = sent(self.chat, "chat/completions", "good");
        let denied = sent(self.denied, "chat/completions", "bad");
        assert!(chat.contains_key("messages"));
        assert!(denied.contains_key("messages"));
        let embedding = sent(self.embedding, "embeddings", "vector");
        assert_eq!(
            embedding["input"],
            Json::List(vec![Json::Text("test from litellm".to_owned())])
        );
        assert_eq!(embedding["dimensions"], Json::Number(Number::from(2_u32)));
        assert!(!embedding.contains_key("messages"));
        let text = sent(self.completion, "completions", "text");
        assert_eq!(text["prompt"], Json::Text("test from litellm".to_owned()));
        assert_eq!(text["max_tokens"], Json::Number(Number::from(7_u32)));
        assert_eq!(text["min_tokens"], Json::Number(Number::from(2_u32)));
        assert!(!text.contains_key("messages"));
    }
}

fn sent(upstream: Serving, path: &str, key: &str) -> JsonObject {
    let request = upstream.finish().unwrap();
    assert_eq!(request.line, format!("POST /v1/{path} HTTP/1.1"));
    assert!(request.head.contains(&format!("Bearer key-{key}")));
    assert!(!request.body.contains("key-"));
    let fields: JsonObject = serde_json::from_str(&request.body).unwrap();
    assert!(!fields.contains_key("api_key"));
    assert!(!fields.contains_key("api_base"));
    assert!(!fields.contains_key("cache"));
    assert!(!fields.contains_key("model_info"));
    assert!(!fields.contains_key("litellm_metadata"));
    fields
}

#[tokio::test]
async fn background_loop_probes_each_row_once_and_feeds_health_and_routing() {
    let upstreams = Upstreams {
        chat: provider("200 OK", CHAT),
        denied: provider("401 Unauthorized", DENIED),
        embedding: provider("200 OK", EMBEDDING),
        completion: provider("200 OK", TEXT),
    };
    let rows = upstreams.rows();
    let settings = "background_health_checks: true\n  enable_health_check_routing: true\n  health_check_concurrency: 2";
    let mut state = state_for(&config(settings, &rows));
    let server = TaskTracker::new();
    Arc::get_mut(&mut state).unwrap().health.tasks = server.clone();
    install_deployments(&state, &rows);
    let (logs, _guard) = capture_logs(Level::DEBUG);
    let app = mount(Router::new(), &state);
    start(&state).await.unwrap();
    start(&state).await.unwrap();
    assert_eq!(server.len(), 1);
    published(&state, 4).await;
    stop(&state).await;
    assert!(!server.is_closed());
    upstreams.assert_calls();
    assert_bounded(&logs.contents());
    let report = get_health(app).await;
    assert_eq!(report.healthy_count, 3);
    assert_eq!(report.unhealthy_count, 1);
    assert_denied(&report.unhealthy_endpoints[0], "bad");
    assert_no_health_headers(&report, "vector");
    assert_no_health_headers(&report, "text");
    let health = &state.token_limits.as_ref().unwrap().health;
    assert_eq!(health.unhealthy().await, BTreeSet::from(["bad".to_owned()]));
}

fn assert_bounded(logs: &str) {
    let summary = logs
        .lines()
        .find(|line| line.contains("health_check_dispatch_summary"))
        .unwrap();
    assert!(summary.contains("mode=bounded"));
    assert!(summary.contains("model_count=4"));
    assert!(summary.contains("max_concurrency=2"));
    assert!(summary.contains("peak_in_flight=2"));
}

fn assert_denied(row: &JsonObject, id: &str) {
    assert_eq!(row["model_id"], Json::Text(id.to_owned()));
    assert_eq!(row["exception_status"], Json::Number(Number::from(401_u16)));
}

fn assert_no_health_headers(report: &Report, id: &str) {
    let row = report
        .healthy_endpoints
        .iter()
        .find(|row| row["model_id"] == Json::Text(id.to_owned()))
        .unwrap();
    assert!(!row.contains_key("x-ratelimit-remaining-requests"));
    assert!(!row.contains_key("x-ratelimit-remaining-tokens"));
    assert!(!row.contains_key("x-ms-region"));
}

#[rstest]
#[case::disabled("background_health_checks: false")]
#[case::zero("background_health_checks: true\n  health_check_interval: 0")]
#[case::negative("background_health_checks: true\n  health_check_interval: -1")]
#[tokio::test]
async fn background_loop_does_not_spawn_when_disabled(#[case] settings: &str) {
    let upstream = provider("200 OK", CHAT);
    let row = chat_row(&upstream, "unused");
    let state = state_for(&config(settings, &row));
    install_deployments(&state, &row);
    let tasks = state.shared.http.tracker.len();
    start(&state).await.unwrap();
    assert_eq!(state.shared.http.tracker.len(), tasks);
    yield_now().await;
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn background_loop_saves_the_result_to_the_server_database() {
    let database = CatalogDatabase::open(2).await;
    let upstream = provider("401 Unauthorized", DENIED);
    let row = chat_row(&upstream, "db");
    let state = database.state(&config("background_health_checks: true", &row));
    install_deployments(&state, &row);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    upstream.finish().unwrap();
    let client = database.pool.session().await.unwrap();
    let saved = client
        .query_one(
            r#"SELECT "model_id", "status", "checked_by" FROM "LiteLLM_HealthCheckTable""#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(saved.get::<_, String>(0), "db");
    assert_eq!(saved.get::<_, String>(1), "unhealthy");
    assert_eq!(saved.get::<_, String>(2), "background_health_check");
    assert!(
        state
            .token_limits
            .as_ref()
            .unwrap()
            .health
            .unhealthy()
            .await
            .is_empty()
    );
    drop(client);
    drop(state);
    database.close().await;
}

#[tokio::test]
async fn background_loop_shares_results_only_when_redis_and_sharing_are_enabled() {
    let redis = RedisFixture::start().await.unwrap();
    let cache = redis_cache(&redis).await;
    let upstream = provider("200 OK", CHAT);
    let row = chat_row(&upstream, "shared-id");
    let settings = "background_health_checks: true\n  use_shared_health_check: true";
    let enabled = config(settings, &row);
    assert!(shared_manager(&state_for(&enabled)).unwrap().is_none());
    let mut startup = StartupOutputs::in_memory(&Arc::default()).unwrap();
    startup.redis.usage = Some(Arc::clone(&cache));
    let state = state_from(&enabled, startup).await;
    install_deployments(&state, &row);
    let (logs, _guard) = capture_logs(Level::INFO);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    assert!(
        logs.contents()
            .contains("Initialized shared health check manager")
    );
    upstream.finish().unwrap();
    let reader = shared_manager(&state).unwrap().unwrap();
    let stored = reader.cached_health_check_results().await.unwrap();
    assert_eq!(
        stored.healthy_endpoints[0]["model_id"],
        Json::Text("shared-id".to_owned())
    );
    assert!(stored.unhealthy_endpoints.is_empty());
    let mut direct = StartupOutputs::in_memory(&Arc::default()).unwrap();
    direct.redis.usage = Some(cache);
    let disabled = config(
        "background_health_checks: true\n  use_shared_health_check: false",
        &row,
    );
    let local = state_from(&disabled, direct).await;
    assert!(shared_manager(&local).unwrap().is_none());
}

#[rstest]
#[case::embedding("embedding", "text-embedding-3-small", "embeddings", EMBEDDING)]
#[case::completion("completion", "gpt-3.5-turbo-instruct", "completions", TEXT)]
#[tokio::test]
async fn background_loop_entry_dispatches_supplied_inputs_without_a_router(
    #[case] mode: &str,
    #[case] model: &str,
    #[case] path: &str,
    #[case] body: &str,
) {
    let upstream = provider("200 OK", body);
    let state = state_for(&empty_config());
    let reader = managed_key(&state);
    let (probe, _) = background_probe(&state);
    let cycle = probe.cycle.load_full();
    let request = ProbeRequest {
        params: JsonObject::from([
            ("model".to_owned(), Json::Text(format!("openai/{model}"))),
            (
                "api_base".to_owned(),
                Json::Text(format!("http://{}/v1", upstream.address)),
            ),
            ("api_key".to_owned(), Json::Text("key-direct".to_owned())),
            ("messages".to_owned(), Json::List(Vec::new())),
        ]),
        mode: Some(mode.to_owned()),
        prompt: "our prompt".to_owned(),
        input: vec!["our input".to_owned()],
    };
    let response = cycle.provider.check(request).await.unwrap();
    assert_eq!(response.region, None);
    let fields = sent(upstream, path, "direct");
    assert!(reader.reads.lock().unwrap().is_empty());
    assert!(!fields.contains_key("messages"));
    if mode == "embedding" {
        assert_eq!(
            fields["input"],
            Json::List(vec![Json::Text("our input".to_owned())])
        );
    } else {
        assert_eq!(fields["prompt"], Json::Text("our prompt".to_owned()));
    }
}

#[tokio::test]
async fn background_loop_foundry_embedding_uses_its_explicit_key_without_fallback() {
    let upstream = provider("200 OK", EMBEDDING);
    let row = format!(
        "  - model_name: foundry
    litellm_params: {{model: azure_ai/embed, api_base: 'http://{}/v1', api_key: key-foundry}}
    model_info: {{id: foundry, mode: embedding}}",
        upstream.address
    );
    let state = state_for(&config("background_health_checks: true", &row));
    install_deployments(&state, &row);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    let body = sent(upstream, "embeddings", "foundry");
    assert_eq!(body["model"], Json::Text("embed".to_owned()));
    assert_eq!(state.health.results.snapshot().healthy_count, 1);
}

#[tokio::test]
async fn background_loop_chat_backed_completion_keeps_hidden_response_headers() {
    let upstream = provider("200 OK", CHAT);
    let row = format!(
        "  - model_name: bridged
    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{}/v1', api_key: key-bridged}}
    model_info: {{id: bridged, mode: completion}}",
        upstream.address
    );
    let state = state_for(&config("background_health_checks: true", &row));
    install_deployments(&state, &row);
    let app = mount(Router::new(), &state);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    let body = sent(upstream, "chat/completions", "bridged");
    assert!(body.contains_key("messages"));
    assert!(!body.contains_key("prompt"));
    let report = get_health(app).await;
    let endpoint = &report.healthy_endpoints[0];
    assert_eq!(
        endpoint["x-ratelimit-remaining-requests"],
        Json::Text("17".to_owned())
    );
    assert_eq!(
        endpoint["x-ratelimit-remaining-tokens"],
        Json::Text("111".to_owned())
    );
    assert_eq!(endpoint["x-ms-region"], Json::Text("east".to_owned()));
}

#[tokio::test]
async fn background_loop_uses_current_rows_and_only_the_enabled_groups() {
    let live = provider("200 OK", CHAT);
    let disabled = provider("200 OK", CHAT);
    let other = provider("200 OK", CHAT);
    let first = chat_row(&live, "live");
    let second = chat_row(&disabled, "disabled")
        .replace("mode: chat", "disable_background_health_check: true");
    let third = chat_row(&other, "other").replace("shared", "other-group");
    let settings = "background_health_checks: true\n  background_health_check_model_groups: [shared]\n  health_check_details: false\n  use_shared_health_check: true";
    let row = format!("{first}{second}{third}");
    let state = state_for(&config(settings, &row));
    start(&state).await.unwrap();
    install_deployments(&state, &row);
    published(&state, 1).await;
    stop(&state).await;
    let result = state.health.results.snapshot();
    assert_eq!(
        result.healthy_endpoints[0]["model_id"],
        Json::Text("live".to_owned())
    );
    assert!(!result.healthy_endpoints[0].contains_key("api_base"));
    live.finish().unwrap();
    assert!(matches!(disabled.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(other.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn background_loop_shutdown_interrupts_a_long_interval() {
    let upstream = provider("200 OK", CHAT);
    let settings = "background_health_checks: true\n  health_check_interval: 3600";
    let row = chat_row(&upstream, "up");
    let state = state_for(&config(settings, &row));
    install_deployments(&state, &row);
    start(&state).await.unwrap();
    published(&state, 1).await;
    upstream.finish().unwrap();
    stop(&state).await;
    assert!(!state.shared.http.tracker.is_closed());
}

#[tokio::test]
async fn background_loop_skips_the_first_cycle_if_shutdown_already_started() {
    let upstream = provider("200 OK", CHAT);
    let row = chat_row(&upstream, "stopped");
    let state = state_for(&config("background_health_checks: true", &row));
    install_deployments(&state, &row);
    state.shared.shutdown.start_shutdown();
    start(&state).await.unwrap();
    stop(&state).await;
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
    assert!(state.health.results.snapshot().healthy_endpoints.is_empty());
}

#[tokio::test]
async fn background_loop_logs_one_start_an_overlap_and_an_empty_group_selection() {
    let upstream = provider("200 OK", CHAT);
    let settings = "background_health_checks: true\n  health_check_interval: 90\n  background_health_check_model_groups: [absent]";
    let row = chat_row(&upstream, "filtered");
    let state = state_for(&config(settings, &row));
    install_deployments(&state, &row);
    let (logs, _guard) = capture_logs(Level::INFO);
    start(&state).await.unwrap();
    start(&state).await.unwrap();
    timeout(LIMIT, async {
        while !logs
            .contents()
            .contains("background_health_check_model_groups matched no deployments")
        {
            yield_now().await;
        }
    })
    .await
    .unwrap();
    stop(&state).await;
    let output = logs.contents();
    assert_eq!(
        output
            .matches("background_health_check_loop_started")
            .count(),
        1
    );
    assert!(output.contains("background_health_check_loop_overlap_detected"));
    assert!(!output.contains("Initialized shared health check manager"));
    assert!(output.contains("interval_seconds=90"));
    assert!(output.contains("thread_count="));
    assert!(output.contains("rss_mb="));
    assert!(output.contains("absent"));
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::throttled_embedding("embedding", "text-embedding-3-small", "429 Too Many Requests", 429)]
#[case::timeout_completion("completion", "gpt-3.5-turbo-instruct", "408 Request Timeout", 408)]
#[tokio::test]
async fn background_loop_keeps_transient_failures_out_of_routing_only(
    #[case] mode: &str,
    #[case] model: &str,
    #[case] status: &str,
    #[case] expected: u16,
) {
    let upstream = provider(
        status,
        r#"{"error":{"message":"busy","type":"server_error"}}"#,
    );
    let row = format!(
        "  - model_name: transient
    litellm_params: {{model: openai/{model}, api_base: 'http://{}/v1', api_key: key-transient}}
    model_info: {{id: transient, mode: {mode}}}
",
        upstream.address
    );
    let settings = "background_health_checks: true\n  enable_health_check_routing: true\n  health_check_ignore_transient_errors: true";
    let state = state_for(&config(settings, &row));
    install_deployments(&state, &row);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    let result = state.health.results.snapshot();
    assert_eq!(
        result.unhealthy_endpoints[0]["exception_status"],
        Json::Number(Number::from(expected))
    );
    let health = &state.token_limits.as_ref().unwrap().health;
    assert!(health.unhealthy().await.is_empty());
    assert!(
        upstream
            .finish()
            .unwrap()
            .head
            .contains("Bearer key-transient")
    );
}

#[tokio::test]
async fn background_loop_filters_disabled_rows_before_deduplicating_ids() {
    let live = provider("200 OK", CHAT);
    let disabled = provider("401 Unauthorized", DENIED);
    let first = chat_row(&live, "duplicate");
    let second = chat_row(&disabled, "duplicate").replace(
        "mode: chat",
        "mode: chat, disable_background_health_check: true",
    );
    let rows = format!("{first}{second}");
    let state = state_for(&config("background_health_checks: true", &rows));
    install_deployments(&state, &rows);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    assert_eq!(state.health.results.snapshot().healthy_count, 1);
    live.finish().unwrap();
    assert!(matches!(disabled.finish(), Err(FixtureError::NoRequest)));
}

fn set_managed_key(reader: &RecordingReader, key: &str) {
    reader
        .answers
        .lock()
        .unwrap()
        .insert(OPENAI_KEY.to_owned(), key.to_owned());
}

fn managed_key(state: &ServerState) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    set_managed_key(&reader, "first-key");
    let live = live_with_reader(
        Arc::clone(&reader),
        Some(vec![OPENAI_KEY.to_owned()]),
        Arc::default(),
    );
    *state.shared.secrets.manager.write().unwrap() = live.lookup.manager.read().unwrap().clone();
    reader
}

#[rstest]
#[case::embedding("embedding", "text-embedding-3-small", EMBEDDING)]
#[case::completion("completion", "gpt-3.5-turbo-instruct", TEXT)]
#[tokio::test]
async fn background_loop_replaces_the_published_result_each_interval(
    #[case] mode: &str,
    #[case] model: &str,
    #[case] body: &str,
) {
    let headers = [("content-type", "application/json")];
    let upstream = serve_each(vec![
        reply("200 OK", &headers, body),
        reply("401 Unauthorized", &headers, DENIED),
    ])
    .unwrap();
    let row = format!(
        "  - model_name: changing
    litellm_params: {{model: openai/{model}, api_base: 'http://{}/v1'}}
    model_info: {{id: changing, mode: {mode}}}",
        upstream.address
    );
    let settings = "background_health_checks: true\n  health_check_interval: 1";
    let state = state_for(&config(settings, &row));
    install_deployments(&state, &row);
    let reader = managed_key(&state);
    start(&state).await.unwrap();
    published(&state, 1).await;
    assert_eq!(state.health.results.snapshot().healthy_count, 1);
    set_managed_key(&reader, "rotated-key");
    let failed = async {
        while state.health.results.snapshot().unhealthy_count != 1 {
            yield_now().await;
        }
    };
    timeout(LIMIT, failed).await.unwrap();
    stop(&state).await;
    let latest = state.health.results.snapshot();
    assert_eq!(latest.healthy_count, 0);
    assert_denied(&latest.unhealthy_endpoints[0], "changing");
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent[0].head.contains("Bearer first-key"));
    assert!(sent[1].head.contains("Bearer rotated-key"));
}

#[rstest]
#[case::embedding(
    "embedding",
    "text-embedding-3-small",
    "azure: true",
    "text-embedding-3-small/embeddings",
    EMBEDDING
)]
#[case::completion(
    "completion",
    "gpt-4o-mini",
    "deployment_id: production",
    "production/chat/completions",
    CHAT
)]
#[tokio::test]
async fn background_loop_applies_azure_overrides(
    #[case] mode: &str,
    #[case] model: &str,
    #[case] options: &str,
    #[case] suffix: &str,
    #[case] body: &str,
) {
    let upstream = provider("200 OK", body);
    let row = format!(
        "  - model_name: overridden
    litellm_params: {{model: openai/{model}, api_base: 'http://{}', api_key: own}}
    model_info: {{id: overridden, mode: {mode}, health_check_params: {{{options}}}}}",
        upstream.address
    );
    let settings = "background_health_checks: true\nlitellm_settings: {api_version: '2024-06-01'}";
    let state = state_for(&config(settings, &row));
    install_deployments(&state, &row);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(
        sent.line,
        format!("POST /openai/deployments/{suffix}?api-version=2024-06-01 HTTP/1.1")
    );
    assert!(sent.head.to_ascii_lowercase().contains("api-key: own"));
    assert_eq!(state.health.results.snapshot().healthy_count, 1);
}

#[tokio::test]
async fn background_loop_embedding_ignores_completion_deployment_id() {
    let upstream = provider("200 OK", EMBEDDING);
    let row = format!(
        "  - model_name: original
    litellm_params: {{model: openai/text-embedding-3-small, api_base: 'http://{}/v1', api_key: key-original}}
    model_info: {{id: original, mode: embedding, health_check_params: {{deployment_id: unrelated}}}}",
        upstream.address
    );
    let state = state_for(&config("background_health_checks: true", &row));
    install_deployments(&state, &row);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    let body = sent(upstream, "embeddings", "original");
    assert_eq!(
        body["model"],
        Json::Text("text-embedding-3-small".to_owned())
    );
    assert!(!body.contains_key("deployment_id"));
    assert_eq!(state.health.results.snapshot().healthy_count, 1);
}

#[rstest]
#[case::alone("timeout: 0.05")]
#[case::before_mock_response("timeout: 0.05, mock_response: mocked")]
#[case::request_timeout("request_timeout: 0.05")]
#[case::precedence("timeout: 0.05, request_timeout: 60")]
#[tokio::test]
async fn background_loop_mock_timeout_precedes_completion_response(#[case] options: &str) {
    let upstream = provider("200 OK", TEXT);
    let row = format!(
        "  - model_name: timed
    litellm_params: {{model: openai/gpt-3.5-turbo-instruct, api_base: 'http://{}/v1', api_key: key-mock}}
    model_info: {{id: timed, mode: completion, health_check_params: {{mock_timeout: true, {options}}}}}",
        upstream.address
    );
    let settings = "background_health_checks: true\n  health_check_details: true";
    let state = state_for(&config(settings, &row));
    install_deployments(&state, &row);
    let started = Instant::now();
    start(&state).await.unwrap();
    published(&state, 1).await;
    assert!(started.elapsed() >= Duration::from_millis(50));
    stop(&state).await;
    let result = state.health.results.snapshot();
    assert_eq!(
        result.unhealthy_endpoints[0]["exception_status"],
        Json::Number(Number::from(408_u16))
    );
    let Json::Text(error) = &result.unhealthy_endpoints[0]["error"] else {
        panic!("missing mock timeout error");
    };
    assert!(error.contains("mock timeout"));
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::embedding("embedding", "text-embedding-3-small", "[0.1]", None)]
#[case::completion("completion", "gpt-3.5-turbo-instruct", "mocked", None)]
#[case::throttled(
    "completion",
    "gpt-3.5-turbo-instruct",
    "litellm.RateLimitError",
    Some(429)
)]
#[tokio::test]
async fn background_loop_configured_mock_needs_no_upstream_request(
    #[case] mode: &str,
    #[case] model: &str,
    #[case] mock: &str,
    #[case] error_status: Option<u16>,
) {
    let upstream = provider("401 Unauthorized", DENIED);
    let row = format!(
        "  - model_name: mock
    litellm_params: {{model: openai/{model}, api_base: 'http://{}/v1', api_key: key-mock}}
    model_info: {{id: mock, mode: {mode}, health_check_params: {{mock_response: {mock}}}}}",
        upstream.address
    );
    let state = state_for(&config("background_health_checks: true", &row));
    install_deployments(&state, &row);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    let results = state.health.results.snapshot();
    if let Some(status) = error_status {
        assert_eq!(
            results.unhealthy_endpoints[0]["exception_status"],
            Json::Number(Number::from(status))
        );
    } else {
        assert_eq!(results.healthy_count, 1);
    }
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::embedding("embedding", "text-embedding-3-small", "embeddings", "input", "")]
#[case::completion("completion", "gpt-3.5-turbo-instruct", "completions", "prompt", "")]
#[case::bridge("completion", "gpt-4o-mini", "chat/completions", "messages", "")]
#[case::custom_headers(
    "completion",
    "gpt-3.5-turbo-instruct",
    "completions",
    "prompt",
    ", health_check_params: {headers: {x-health-source: operator, x-api-key: private-header}, min_tokens: 2}"
)]
#[case::extra_headers(
    "completion",
    "gpt-3.5-turbo-instruct",
    "completions",
    "prompt",
    ", health_check_params: {extra_headers: {x-health-source: operator}}"
)]
#[case::merged_headers(
    "completion",
    "gpt-3.5-turbo-instruct",
    "completions",
    "prompt",
    ", health_check_params: {headers: {x-health-source: overridden, x-api-key: private-header}, extra_headers: {x-health-source: operator}, min_tokens: 2}"
)]
#[tokio::test]
async fn background_loop_failed_probe_includes_a_masked_raw_request(
    #[case] mode: &str,
    #[case] model: &str,
    #[case] path: &str,
    #[case] input: &str,
    #[case] options: &str,
) {
    let upstream = provider("401 Unauthorized", DENIED);
    let row = format!(
        "  - model_name: failing
    litellm_params: {{model: openai/{model}, api_base: 'http://{}/v1', api_key: key-sensitive}}
    model_info: {{id: failing, mode: {mode}{options}}}",
        upstream.address
    );
    let settings = "background_health_checks: true\n  health_check_details: true";
    let state = state_for(&config(settings, &row));
    install_deployments(&state, &row);
    let app = mount(Router::new(), &state);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    let sent_body = sent(upstream, path, "sensitive");
    let report = get_health(app).await;
    let failed = &report.unhealthy_endpoints[0];
    assert_denied(failed, "failing");
    assert_raw_request(failed, &sent_body, input, options);
}

fn assert_raw_request(failed: &JsonObject, sent_body: &JsonObject, input: &str, options: &str) {
    let record = diagnostics::object(failed, "raw_request_typed_dict");
    let body = diagnostics::object(record, "raw_request_body");
    assert!(sent_body.contains_key(input));
    if input == "input" {
        assert_eq!(body, sent_body);
    } else if options.is_empty() {
        assert_eq!(body[input], sent_body[input]);
        assert_eq!(body["model"], sent_body["model"]);
        assert_eq!(body["extra_body"], Json::Object(JsonObject::new()));
    }
    assert_eq!(record["raw_request_api_base"], failed["api_base"]);
    let headers = diagnostics::object(record, "raw_request_headers");
    if input == "input" {
        assert!(headers.is_empty());
    } else if !options.is_empty() {
        assert_text_arguments(body, headers, sent_body, options.contains("min_tokens"));
    } else {
        if input == "prompt" {
            assert_eq!(
                headers["content-type"],
                Json::Text("application/json".to_owned())
            );
        } else {
            assert!(!body.contains_key("prompt"));
        }
        let Json::Text(authorization) = &headers["Authorization"] else {
            panic!("missing masked authorization header");
        };
        assert!(authorization.contains("****"));
    }
    let written = serde_json::to_string(record).unwrap();
    assert!(!written.contains("key-sensitive"));
    assert!(!written.contains("private-header"));
}

fn assert_text_arguments(
    body: &JsonObject,
    headers: &JsonObject,
    sent: &JsonObject,
    extension: bool,
) {
    let Json::Object(extra_headers) = &body["extra_headers"] else {
        panic!("missing SDK headers");
    };
    assert_eq!(
        headers["x-health-source"],
        Json::Text("operator".to_owned())
    );
    assert_eq!(extra_headers["x-health-source"], headers["x-health-source"]);
    assert_eq!(body["prompt"], sent["prompt"]);
    assert!(!body.contains_key("min_tokens"));
    if extension {
        assert!(headers.contains_key("x-api-key"));
        let Json::Object(extra_body) = &body["extra_body"] else {
            panic!("missing SDK extra_body");
        };
        assert_eq!(extra_body["min_tokens"], Json::Number(Number::from(2_u32)));
        assert_eq!(sent["min_tokens"], extra_body["min_tokens"]);
    }
}

#[tokio::test]
async fn background_loop_failed_titan_embedding_logs_the_signed_provider_request() {
    let upstream = provider("401 Unauthorized", r#"{"message":"access denied"}"#);
    let base = format!("http://{}", upstream.address);
    let row = format!(
        "  - model_name: titan
    litellm_params: {{model: bedrock/amazon.titan-embed-text-v1, api_base: '{base}', aws_region_name: eu-west-1, aws_access_key_id: probe-access, aws_secret_access_key: probe-secret, aws_session_token: probe-token}}
    model_info: {{id: titan, mode: embedding}}"
    );
    let settings = "background_health_checks: true\n  health_check_details: true";
    let state = state_for(&config(settings, &row));
    install_deployments(&state, &row);
    let app = mount(Router::new(), &state);
    start(&state).await.unwrap();
    published(&state, 1).await;
    stop(&state).await;
    let sent = upstream.finish().unwrap();
    let path = "/model/amazon.titan-embed-text-v1/invoke";
    assert_eq!(sent.line, format!("POST {path} HTTP/1.1"));
    assert!(sent.head.contains("Credential=probe-access/"));
    assert!(sent.head.contains("x-amz-security-token: probe-token"));
    let report = get_health(app).await;
    let failed = &report.unhealthy_endpoints[0];
    assert_titan_record(failed, &format!("{base}{path}"), &sent.body);
}

fn assert_titan_record(failed: &JsonObject, endpoint: &str, sent: &str) {
    let Json::Object(record) = &failed["raw_request_typed_dict"] else {
        panic!("missing Bedrock request");
    };
    assert_eq!(
        record["raw_request_api_base"],
        Json::Text(endpoint.to_owned())
    );
    let body: JsonObject = serde_json::from_str(sent).unwrap();
    assert_eq!(
        body["inputText"],
        Json::Text("test from litellm".to_owned())
    );
    assert_eq!(record["raw_request_body"], Json::Object(body));
    let Json::Object(headers) = &record["raw_request_headers"] else {
        panic!("missing signed headers");
    };
    let masked = |name| {
        headers.iter().any(|(key, value)| {
            key.eq_ignore_ascii_case(name)
                && matches!(value, Json::Text(text) if text.contains("****"))
        })
    };
    assert!(masked("authorization"));
    assert!(masked("x-amz-security-token"));
    assert!(!serde_json::to_string(record).unwrap().contains("probe-"));
}

#[test]
fn background_loop_health_headers_only_come_from_hidden_headers() {
    let hidden = JsonObject::from([
        (
            "additional_headers".to_owned(),
            Json::Object(JsonObject::from([(
                "llm_provider-x-ms-region".to_owned(),
                Json::Text("east".to_owned()),
            )])),
        ),
        (
            "headers".to_owned(),
            Json::Object(JsonObject::from([(
                "x-ms-region".to_owned(),
                Json::Text("west".to_owned()),
            )])),
        ),
    ]);
    let response = probe_reply(Ok((Output::Message(Json::Null), hidden))).unwrap();
    assert_eq!(
        response.hidden_headers,
        BTreeMap::from([("x-ms-region".to_owned(), "west".to_owned())])
    );
}
