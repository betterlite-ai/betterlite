#![cfg(test)]

use std::collections::BTreeMap;
use std::io::Read as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::app::inference::router_completion::tests::install_router;
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use flate2::read::GzDecoder;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::{JoinSet, yield_now};
use tokio::time::{Instant, advance, sleep, timeout};
use tower::ServiceExt as _;

use super::capture_logs;
use crate::app::inference::evals::tests::capture;
use crate::health_services::mock_requests::MOCK_REQUEST;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::{router, state_for, state_in};

const PROJECTS: &str = r#"{"data":[{"id":"prj-one","name":"One","organization":{"id":"org","name":"Org"},"metadata":{}}]}"#;

pub(super) fn config(environment: BTreeMap<String, String>) -> Config {
    let loader = ConfigLoader {
        lookup: environment,
    };
    loader
        .load("general_settings:\n  master_key: sk-health-master\n")
        .unwrap()
}

pub(super) async fn get_health(app: Router, path: &str) -> Response {
    let request = Request::get(path)
        .header("authorization", "Bearer sk-health-master")
        .body(Body::empty())
        .unwrap();
    app.oneshot(request).await.unwrap()
}

struct Recorder(Mutex<Vec<(Arc<LoggerEvent>, Arc<SuccessCall>)>>);

#[async_trait]
impl CallbackLogger for Recorder {
    fn callback_name(&self) -> &'static str {
        "datadog"
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.0.lock().unwrap().push((event, call));
        Ok(())
    }
}

#[tokio::test]
async fn mock_callback_service_uses_the_mounted_health_service_adapter() {
    let state = state_for(&config(BTreeMap::new()));
    let recorder = Arc::new(Recorder(Mutex::new(Vec::new())));
    let sink: Arc<dyn CallbackLogger> = Arc::<Recorder>::clone(&recorder);
    let identity = CallbackIdentity {
        class_name: String::from("datadog"),
        attributes: IndexMap::new(),
    };
    let registration = state.shared.callbacks.write().unwrap().register(
        identity,
        CallbackSink::Logger(sink),
        CallbackList::Success,
    );
    assert_eq!(registration, Registration::Registered);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let response = get_health(application, "/health/services?service=datadog").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    assert!(text.contains("Mock LLM request made - check datadog."));
    drain_tasks(&state).await;

    let deliveries = recorder.0.lock().unwrap();
    let [(event, call)] = deliveries.as_slice() else {
        panic!("expected exactly one callback, got {}", deliveries.len());
    };
    assert_eq!(
        call.call_details.get("model"),
        Some(&Json::Text(MOCK_REQUEST.model.to_owned()))
    );
    assert_eq!(
        call.call_details.get("user"),
        Some(&Json::Text(MOCK_REQUEST.user.to_owned()))
    );
    let messages = serde_json::to_string(&event.payload.messages).unwrap();
    assert!(messages.contains(MOCK_REQUEST.messages[0].content));
    let completion = serde_json::to_string(&call.response).unwrap();
    assert!(completion.contains(MOCK_REQUEST.mock_response));
}

#[rstest]
#[case::retry_after_initial_failure(Duration::ZERO, "2", StatusCode::OK)]
#[case::configured_timeout(Duration::from_millis(500), "0.1", StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn langfuse_probes_the_configured_host_and_timeout(
    #[case] pause: Duration,
    #[case] seconds: &str,
    #[case] expected: StatusCode,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let attempts = Arc::new(Mutex::new(0_usize));
    let recorded = Arc::clone(&attempts);
    let provider = Router::new().route(
        "/api/public/projects",
        get(move || {
            let first = {
                let mut count = recorded.lock().unwrap();
                *count = count.saturating_add(1);
                *count == 1
            };
            async move {
                sleep(pause).await;
                let status = if first {
                    StatusCode::INTERNAL_SERVER_ERROR
                } else {
                    StatusCode::OK
                };
                (status, PROJECTS)
            }
        }),
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, provider).await.unwrap() });
    let settings = config(BTreeMap::from([
        (String::from("LANGFUSE_HOST"), host),
        (String::from("LANGFUSE_PUBLIC_KEY"), String::from("pk-test")),
        (String::from("LANGFUSE_SECRET_KEY"), String::from("sk-test")),
        (String::from("LANGFUSE_TIMEOUT"), seconds.to_owned()),
    ]));
    let app = router(state_for(&settings), Router::new(), Router::new());
    let response = get_health(app, "/health/services?service=langfuse").await;
    assert_eq!(response.status(), expected);
    assert_eq!(*attempts.lock().unwrap(), 2);
}

#[rstest]
#[case::datadog("datadog", StatusCode::INTERNAL_SERVER_ERROR, "DD_API_KEY is not set")]
#[case::metrics("datadog_metrics", StatusCode::OK, "Datadog Metrics is healthy")]
#[case::galileo(
    "galileo",
    StatusCode::OK,
    "GALILEO_PROJECT_ID environment variable not set"
)]
#[case::pointfive("pointfive", StatusCode::OK, "pointfive logging requires an api key")]
#[case::new_relic("newrelic", StatusCode::OK, "New Relic integration is disabled")]
#[tokio::test]
async fn integration_services_report_missing_credentials(
    #[case] service: &str,
    #[case] status: StatusCode,
    #[case] message: &str,
) {
    let app = router(
        state_for(&config(BTreeMap::new())),
        Router::new(),
        Router::new(),
    );
    let response = get_health(app, &format!("/health/services?service={service}")).await;
    assert_eq!(response.status(), status);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    assert!(std::str::from_utf8(&body).unwrap().contains(message));
}

#[tokio::test]
async fn configured_new_relic_reports_the_unavailable_agent() {
    let environment = BTreeMap::from([
        (
            String::from("NEW_RELIC_LICENSE_KEY"),
            String::from("license"),
        ),
        (
            String::from("NEW_RELIC_APP_NAME"),
            String::from("health-app"),
        ),
    ]);
    let state = state_in(&config(BTreeMap::new()), environment);
    let app = router(state, Router::new(), Router::new());
    let (logs, _guard) = capture_logs();
    let response = get_health(app, "/health/services?service=newrelic").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(logs.text().contains("New Relic Python agent not installed"));
}

#[tokio::test]
async fn datadog_logs_posts_a_compressed_event_to_the_agent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (observed, mut requests) = mpsc::channel(1);
    let agent = Router::new().route(
        "/api/v2/logs",
        post(move |request: Request<Body>| {
            let captured = observed.clone();
            async move {
                let (parts, body) = request.into_parts();
                let raw = to_bytes(body, 8192_usize).await.unwrap();
                captured.try_send((parts.headers, raw)).unwrap();
                StatusCode::ACCEPTED
            }
        }),
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, agent).await.unwrap() });
    let environment = BTreeMap::from([
        (
            String::from("LITELLM_DD_AGENT_HOST"),
            address.ip().to_string(),
        ),
        (
            String::from("LITELLM_DD_AGENT_PORT"),
            address.port().to_string(),
        ),
        (String::from("DD_API_KEY"), String::from("dd-health")),
    ]);
    let state = state_in(&config(BTreeMap::new()), environment);
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, "/health/services?service=datadog").await;
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("Datadog is healthy")
    );
    let (headers, encoded) = requests.try_recv().unwrap();
    assert_eq!(headers["dd-api-key"], "dd-health");
    assert_eq!(headers["content-encoding"], "gzip");
    let mut decoded = String::new();
    GzDecoder::new(encoded.as_ref())
        .read_to_string(&mut decoded)
        .unwrap();
    assert!(decoded.contains("test_id"));
}

#[tokio::test]
async fn datadog_metrics_reads_its_api_key_before_upload() {
    let environment = BTreeMap::from([(String::from("DD_API_KEY"), String::from("invalid\nkey"))]);
    let state = state_in(&config(BTreeMap::new()), environment);
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, "/health/services?service=datadog_metrics").await;
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("metric key cannot be carried in a header")
    );
}

#[rstest]
#[case::galileo(
    "galileo", "GALILEO_BASE_URL",
    &[("GALILEO_PROJECT_ID", "project"), ("GALILEO_API_KEY", "galileo-health")],
    "GET /current_user HTTP/1.1", "galileo-api-key: galileo-health", "Galileo is healthy"
)]
#[case::pointfive(
    "pointfive", "POINTFIVE_API_URL", &[("POINTFIVE_API_KEY", "pointfive-health")],
    "POST /ping HTTP/1.1", "authorization: bearer pointfive-health", "PointFive is healthy"
)]
#[tokio::test]
async fn integration_services_forward_the_configured_credentials(
    #[case] service: &str,
    #[case] url_variable: &str,
    #[case] settings: &[(&str, &str)],
    #[case] request_line: &str,
    #[case] authorization: &str,
    #[case] message: &str,
) {
    let upstream = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let mut environment: BTreeMap<String, String> = settings
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    environment.insert(
        url_variable.to_owned(),
        format!("http://{}", upstream.address),
    );
    let state = state_in(&config(BTreeMap::new()), environment.clone());
    // the test state's live map starts empty, and the pointfive check reads only that map
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .extend(environment);
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, &format!("/health/services?service={service}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    assert!(std::str::from_utf8(&body).unwrap().contains(message));
    let captured = timeout(Duration::from_secs(10), capture(upstream))
        .await
        .expect("the integration health fixture finishes")
        .unwrap();
    assert_eq!(captured.line, request_line);
    assert!(captured.head.to_ascii_lowercase().contains(authorization));
}

#[tokio::test]
async fn sqs_sends_a_signed_health_payload_to_the_configured_queue() {
    let upstream = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let yaml = format!(
        "general_settings:\n  master_key: sk-health-master\ncallback_settings:\n  aws_sqs:\n    sqs_queue_url: http://{}/account/queue\n    sqs_region_name: us-east-1\n    sqs_aws_access_key_id: health-access-key\n    sqs_aws_secret_access_key: health-secret-key\n",
        upstream.address
    );
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap();
    let app = router(state_for(&settings), Router::new(), Router::new());
    let response = get_health(app, "/health/services?service=sqs").await;
    assert_eq!(response.status(), StatusCode::OK);
    let captured = timeout(Duration::from_secs(10), capture(upstream))
        .await
        .expect("the SQS health fixture finishes")
        .unwrap();
    assert_eq!(captured.line, "POST /account/queue HTTP/1.1");
    assert!(captured.body.contains("sqs-health-check"));
    assert!(captured.head.contains("Credential=health-access-key/"));
}

#[tokio::test]
async fn missing_sqs_queue_is_logged_without_failing_the_service_check() {
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "general_settings:\n  master_key: sk-health-master\ncallback_settings:\n  aws_sqs:\n    sqs_region_name: us-east-1\n    sqs_aws_access_key_id: health-access-key\n    sqs_aws_secret_access_key: health-secret-key\n",
    )
    .unwrap();
    let app = router(state_for(&settings), Router::new(), Router::new());
    let (logs, _guard) = capture_logs();
    let response = get_health(app, "/health/services?service=sqs").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("\"status\":\"healthy\"")
    );
    assert!(logs.text().contains("Error sending to SQS"));
}

#[tokio::test]
async fn langfuse_mock_skips_initialization_and_keeps_auth_local() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let settings = config(BTreeMap::from([
        (
            String::from("LANGFUSE_HOST"),
            listener.local_addr().unwrap().to_string(),
        ),
        (String::from("LANGFUSE_PUBLIC_KEY"), String::from("pk-test")),
        (String::from("LANGFUSE_SECRET_KEY"), String::from("sk-test")),
        (String::from("LANGFUSE_MOCK"), String::from("true")),
        (String::from("LANGFUSE_TIMEOUT"), String::from("0.1")),
    ]));
    let app = router(state_for(&settings), Router::new(), Router::new());
    let response = get_health(app, "/health/services?service=langfuse").await;
    // The mock HTTP reply has no projects, so auth must still validate the reply.
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

// Keep Tokio from advancing to a deadline while the kernel is delivering loopback traffic.
async fn delayed_fixture(listener: TcpListener, vendor: Router) -> JoinSet<()> {
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, vendor).await.unwrap() });
    tasks.spawn(async {
        loop {
            yield_now().await;
        }
    });
    yield_now().await;
    tasks
}

#[tokio::test(start_paused = true)]
async fn langfuse_allows_two_successful_project_lookups_over_thirty_seconds() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let settings = config(BTreeMap::from([
        (
            String::from("LANGFUSE_HOST"),
            listener.local_addr().unwrap().to_string(),
        ),
        (String::from("LANGFUSE_PUBLIC_KEY"), String::from("pk-test")),
        (String::from("LANGFUSE_SECRET_KEY"), String::from("sk-test")),
    ]));
    let vendor = Router::new().route(
        "/api/public/projects",
        get(|| async {
            advance(Duration::from_secs(16)).await;
            PROJECTS
        }),
    );
    let _fixture = delayed_fixture(listener, vendor).await;
    let app = router(state_for(&settings), Router::new(), Router::new());
    let started = Instant::now();
    let response = get_health(app, "/health/services?service=langfuse").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(started.elapsed() >= Duration::from_secs(32));
}

#[rstest]
#[case::policy(60, 50)]
#[case::deployment(100, 85)]
#[tokio::test(start_paused = true)]
async fn live_health_allows_successive_probe_waves(#[case] limit: u64, #[case] delay: u64) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let yaml = format!(
        "general_settings:\n  master_key: sk-health-master\n  health_check_concurrency: 1\nmodel_list:\n  - model_name: first\n    litellm_params: {{model: openai/gpt-4o-mini, api_base: http://{0}/v1, api_key: health-provider-key, timeout: 180}}\n    model_info: {{id: first-id, health_check_timeout: {limit}}}\n  - model_name: second\n    litellm_params: {{model: openai/gpt-4o-mini, api_base: http://{0}/v1, api_key: health-provider-key, timeout: 180}}\n    model_info: {{id: second-id, health_check_timeout: {limit}}}\n",
        listener.local_addr().unwrap()
    );
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap();
    let state = state_for(&settings);
    assert!(install_router(&state, false));
    let vendor = Router::new().route("/v1/chat/completions", post(move || async move {
        advance(Duration::from_secs(delay)).await;
        ([("content-type","application/json")],r#"{"id":"chatcmpl-health","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#)
    }));
    let _fixture = delayed_fixture(listener, vendor).await;
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, "/health").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    assert!(
        std::str::from_utf8(&bytes)
            .unwrap()
            .contains("\"healthy_count\":2")
    );
}
