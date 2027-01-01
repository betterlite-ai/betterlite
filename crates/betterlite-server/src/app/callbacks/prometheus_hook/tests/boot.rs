use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Received;
use betterlite_http_fixture::server::serve;
use betterlite_sdk::call_setup::RequestMap;
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use crate::app::inference::chat_stream::tests::{DONE, FIRST, LAST, booted, config};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::app::start;
use crate::routes::chat::call_hooks::tests::{drain_tasks, posted};

const CALLBACKS: &str = "litellm_settings:\n  callbacks: [prometheus]\n";
const CHAT: &str = "/v1/chat/completions";
const ASKED: &str = r#"{"model":"chat","messages":[{"role":"user","content":"hi"}]}"#;
const ASKED_STREAM: &str =
    r#"{"model":"chat","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
const ANSWER: &str = r#"{"id":"c1","object":"chat.completion","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
const PROXY_TOTAL: &str = "litellm_proxy_total_requests_metric_total";
// num_retries 0 keeps the provider 429 to one upstream call
const NO_RETRIES: &str =
    "litellm_settings:\n  callbacks: [prometheus]\nrouter_settings:\n  num_retries: 0\n";
const RATE_LIMITED: &str = r#"{"error":{"message":"Rate limit reached","type":"requests","param":null,"code":"rate_limit_exceeded"}}"#;
// a master key with no database, and /metrics/ left open to the scrape
const MASTER_KEY: &str = "general_settings:\n  master_key: oracle-master\nlitellm_settings:\n  callbacks: [prometheus]\n  require_auth_for_metrics_endpoint: false\n";

// one request through the booted app, the config lines after its model list and the status it answers with
struct Call {
    extra: &'static str,
    request: Request<Body>,
    status: StatusCode,
}

// a chat through the prometheus callback that the upstream answers
fn chat(asked: &str) -> Call {
    Call {
        extra: CALLBACKS,
        request: posted(CHAT, asked),
        status: StatusCode::OK,
    }
}

// launch() runs app::start before it serves, and the success log runs on the server's tracker, so the scrape waits for it
async fn scraped(upstream_answer: Vec<u8>, call: Call) -> (String, Result<Received, FixtureError>) {
    let upstream = serve(upstream_answer, Duration::ZERO).unwrap();
    let (app, state) = booted(&config(&upstream.address.to_string(), call.extra)).await;
    start(&state).await.unwrap();
    let answered = app.clone().oneshot(call.request).await.unwrap();
    assert_eq!(answered.status(), call.status);
    to_bytes(answered.into_body(), usize::MAX).await.unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    let received = tasks.join_next().await.unwrap().unwrap();
    drain_tasks(&state).await;
    (metrics(app).await, received)
}

async fn metrics(app: Router) -> String {
    let scrape = Request::get("/metrics/").body(Body::empty()).unwrap();
    let response = app.oneshot(scrape).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

// the value text of every sample called `name` that carries each label pair, in scrape order
fn sample_values(scrape: &str, name: &str, labels: &[(&str, &str)]) -> Vec<String> {
    let mut values = Vec::new();
    for line in scrape.lines() {
        let Some(rest) = line.strip_prefix(name) else {
            continue;
        };
        let Some((head, value)) = rest.rsplit_once(' ') else {
            continue;
        };
        if !head.is_empty() && !head.starts_with('{') {
            continue;
        }
        let carried = labels.iter().all(|(label, wanted)| {
            let pair = format!("{label}=\"{wanted}\"");
            head.starts_with(&format!("{{{pair}")) || head.contains(&format!(",{pair}"))
        });
        if carried {
            values.push(value.to_owned());
        }
    }
    values
}

#[rstest]
#[case::proxy_requests(PROXY_TOTAL, &[("status_code", "200")], "1.0")]
#[case::requests("litellm_requests_metric_total", &[], "1.0")]
#[case::input_tokens("litellm_input_tokens_metric_total", &[], "5.0")]
#[case::output_tokens("litellm_output_tokens_metric_total", &[], "2.0")]
#[case::total_tokens("litellm_total_tokens_metric_total", &[], "7.0")]
#[case::deployment_successes("litellm_deployment_success_responses_total", &[], "1.0")]
#[case::deployment_requests("litellm_deployment_total_requests_total", &[], "1.0")]
#[case::request_latency("litellm_request_total_latency_metric_count", &[], "1.0")]
#[case::api_latency("litellm_llm_api_latency_metric_count", &[], "1.0")]
#[tokio::test]
async fn a_chat_completion_leaves_its_sample_on_the_scrape(
    #[case] name: &str,
    #[case] labels: &[(&str, &str)],
    #[case] value: &str,
) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let (scrape, received) = scraped(answer, chat(ASKED)).await;
    received.unwrap();
    assert_eq!(sample_values(&scrape, name, labels), [value], "{scrape}");
}

// the stream logs once when its body drains, and the proxy success hook adds nothing
#[tokio::test]
async fn a_stream_counts_one_proxy_request() {
    let events = format!("{FIRST}{LAST}{DONE}");
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], &events);
    let (scrape, received) = scraped(answer, chat(ASKED_STREAM)).await;
    received.unwrap();
    assert_eq!(
        sample_values(&scrape, PROXY_TOTAL, &[]),
        ["1.0"],
        "{scrape}"
    );
}

// the failure event counts the LLM and deployment failure, the proxy failure hook the client's 429, and no success is logged
#[rstest]
#[case::llm_api_failures("litellm_llm_api_failed_requests_metric_total", &[], &["1.0"])]
#[case::deployment_failures("litellm_deployment_failure_responses_total", &[], &["1.0"])]
#[case::proxy_failures("litellm_proxy_failed_requests_metric_total", &[("exception_status", "429")], &["1.0"])]
#[case::proxy_requests(PROXY_TOTAL, &[("status_code", "429")], &["1.0"])]
#[case::no_requests("litellm_requests_metric_total", &[], &[])]
#[tokio::test]
async fn a_provider_429_leaves_its_failure_samples_on_the_scrape(
    #[case] name: &str,
    #[case] labels: &[(&str, &str)],
    #[case] values: &[&str],
) {
    let answer = reply(
        "429 Too Many Requests",
        &[("content-type", "application/json")],
        RATE_LIMITED,
    );
    let call = Call {
        extra: NO_RETRIES,
        request: posted(CHAT, ASKED),
        status: StatusCode::TOO_MANY_REQUESTS,
    };
    let (scrape, received) = scraped(answer, call).await;
    received.unwrap();
    assert_eq!(sample_values(&scrape, name, labels), values, "{scrape}");
}

fn fallback_config(primary: &str, backup: &str) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_key: sk-test\n      api_base: http://{primary}/v1\n  - model_name: backup\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_key: sk-test\n      api_base: http://{backup}/v1\nlitellm_settings:\n  callbacks: [prometheus]\nrouter_settings:\n  num_retries: 0\n  fallbacks: [{{chat: [backup]}}]\n"
    )
}

// the chat route doesn't run the fallback walk yet (B10418), so the router's completion call drives it
#[rstest]
#[case::backup_answers(
    "200 OK",
    ANSWER,
    true,
    "litellm_deployment_successful_fallbacks_total",
    "litellm_deployment_failed_fallbacks_total"
)]
#[case::backup_fails(
    "429 Too Many Requests",
    RATE_LIMITED,
    false,
    "litellm_deployment_failed_fallbacks_total",
    "litellm_deployment_successful_fallbacks_total"
)]
#[tokio::test]
async fn a_routed_fallback_counts_its_outcome_on_the_scrape(
    #[case] backup_status: &str,
    #[case] backup_body: &str,
    #[case] answers: bool,
    #[case] counted: &str,
    #[case] untouched: &str,
) {
    let json = [("content-type", "application/json")];
    let limited = reply("429 Too Many Requests", &json, RATE_LIMITED);
    let primary = serve(limited, Duration::ZERO).unwrap();
    let backup = serve(reply(backup_status, &json, backup_body), Duration::ZERO).unwrap();
    let source = fallback_config(&primary.address.to_string(), &backup.address.to_string());
    let (app, state) = booted(&source).await;
    assert!(install_router(&state, false));
    start(&state).await.unwrap();
    let calls = router_calls(&state).unwrap();
    let request: RequestMap = serde_json::from_str(ASKED).unwrap();
    let answered = calls.completion.acompletion(request, None, None).await;
    assert_eq!(answered.is_ok(), answers);
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || (primary.finish(), backup.finish()));
    let (primary_request, backup_request) = tasks.join_next().await.unwrap().unwrap();
    primary_request.unwrap();
    backup_request.unwrap();
    drain_tasks(&state).await;
    let scrape = metrics(app).await;
    let labels = [("requested_model", "chat"), ("fallback_model", "backup")];
    assert_eq!(
        sample_values(&scrape, counted, &labels),
        ["1.0"],
        "{scrape}"
    );
    assert!(
        sample_values(&scrape, untouched, &[]).is_empty(),
        "{scrape}"
    );
}

// with no database a wrong key is LiteLLM's 400 no_db_connection, counted once under the key as sent, since only sk- keys are hashed and only a 401 drops the key
#[rstest]
#[case::failed("litellm_proxy_failed_requests_metric_total", "exception_status")]
#[case::proxy_requests(PROXY_TOTAL, "status_code")]
#[tokio::test]
async fn a_wrong_key_counts_one_failed_proxy_request(#[case] name: &str, #[case] label: &str) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let request = Request::post(CHAT)
        .header("content-type", "application/json")
        .header("x-api-key", "wrong-key")
        .body(Body::from(ASKED))
        .unwrap();
    let call = Call {
        extra: MASTER_KEY,
        request,
        status: StatusCode::BAD_REQUEST,
    };
    let (scrape, received) = scraped(answer, call).await;
    assert!(matches!(received, Err(FixtureError::NoRequest)));
    assert_eq!(
        sample_values(
            &scrape,
            name,
            &[(label, "400"), ("hashed_api_key", "wrong-key")]
        ),
        ["1.0"],
        "{scrape}"
    );
}
