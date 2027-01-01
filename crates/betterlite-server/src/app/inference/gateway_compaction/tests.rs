#![cfg(test)]

use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, HeaderValue};
use axum::http::request::Parts;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use betterlite_router::compaction_executor::native_compaction_call;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::python_hooks::PythonHooks;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::Number;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{GatewayCompaction, compaction_context};
use crate::app::inference::native_compaction::target::LoopbackTarget;
use crate::routes::chat::call_hooks::tests::posted;
use crate::routing::strategy_registration::start;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;

const JSON_TYPE: (&str, &str) = ("content-type", "application/json");
const FAILED: &str = r#"{"type":"error","error":{"type":"api_error","message":"compactor broke"}}"#;
const COMPACTED: &str = r#"{"id":"msg_summary","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"compaction","signature":"sig","content":"the summary"}],"stop_reason":"compaction","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
const CHAT_ANSWER: &str = r#"{"id":"answer","model":"gpt-4o-mini","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
const RESPONSES_ANSWER: &str = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o-mini","output":[],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;
const CHILD_FAILED: &str = "Native compaction child request failed (HTTP 500)";
const CALLER_AUTH: &str = "Bearer sk-master";

fn config(upstream: &str) -> String {
    format!(
        "model_list:
  - model_name: auto-compact
    model_info: {{id: auto-compact-id}}
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers: {{SIMPLE: tier-model, MEDIUM: tier-model, COMPLEX: tier-model, REASONING: tier-model}}
        context_compaction: {{model: compactor-model, trigger_ratio: 0.5, max_tokens: 512}}
  - model_name: tier-model
    model_info: {{id: tier-id}}
    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{upstream}/v1', api_key: sk-test}}
  - model_name: compactor-model
    model_info: {{id: compactor-id}}
    litellm_params: {{model: anthropic/claude-sonnet-4-6, api_base: 'http://{upstream}/v1', api_key: sk-test}}
router_settings:
  routing_strategy: simple-shuffle
  num_retries: 0
general_settings:
  master_key: sk-master
"
    )
}

fn environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        (String::from("INITIAL_RETRY_DELAY"), String::from("0")),
        (String::from("MAX_RETRY_DELAY"), String::from("0")),
        (String::from("JITTER"), String::from("0")),
    ])
}

// the booted proxy's routes, with the loopback target its router stack installs and the tier's small window
async fn booted(upstream: &str) -> Router {
    let loaded = ConfigLoader {
        lookup: environment(),
    }
    .load(&config(upstream))
    .unwrap();
    let executor = chat_executor(&loaded, &BTreeMap::new(), StdRng::seed_from_u64(7)).unwrap();
    let shared = shared_from_process(&loaded, &executor, Arc::new(PythonHooks::new(None))).unwrap();
    let (app, state) = application(&loaded, executor, shared, &TaskTracker::new())
        .await
        .unwrap();
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    // betterlite-config declares no model_info token-limit keys, so the test hands the rows their values here
    for entry in &mut parts.entries {
        if matches!(entry.model_name.as_str(), "auto-compact" | "tier-model") {
            entry.model_info.insert(
                String::from("max_input_tokens"),
                Json::Number(Number::from(1_200_u32)),
            );
            entry.model_info.insert(
                String::from("max_output_tokens"),
                Json::Number(Number::from(200_u32)),
            );
        }
        // the summary child fits 4000 * 0.9 - 512 tokens, and a child over that is refused
        if entry.model_name == "compactor-model" {
            entry.model_info.insert(
                String::from("max_input_tokens"),
                Json::Number(Number::from(4_000_u32)),
            );
        }
    }
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    start(&state).await.unwrap();
    app
}

// four turns of about 400 tokens each against the tier's 1200 * 0.5 token budget, then the turn the caller asks
fn turns() -> String {
    let filler = "alpha ".repeat(400);
    format!(
        r#"[{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"latest question"}}]"#
    )
}

// the chat and Messages routes take the same body
fn messages_body() -> String {
    format!(
        r#"{{"model":"auto-compact","max_tokens":100,"messages":{}}}"#,
        turns()
    )
}

fn responses_body() -> String {
    format!(r#"{{"model":"auto-compact","input":{}}}"#, turns())
}

async fn text_of(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    from_utf8(&bytes).unwrap().to_owned()
}

async fn routed(
    path: &str,
    body: &str,
    replies: Vec<Vec<u8>>,
) -> (StatusCode, String, Vec<Captured>) {
    let upstream = serve_each(replies).unwrap();
    let app = booted(&upstream.address.to_string()).await;
    let response = app.oneshot(authorized(path, body)).await.unwrap();
    let (status, text) = read(response).await;
    (status, text, upstream.finish().unwrap())
}

// the proxy has a master key, so a summary child that lost the caller's Authorization would be refused
fn authorized(path: &str, body: &str) -> Request<Body> {
    let mut request = posted(path, body);
    request
        .headers_mut()
        .insert(AUTHORIZATION, HeaderValue::from_static(CALLER_AUTH));
    request
}

async fn read(response: Response) -> (StatusCode, String) {
    let status = response.status();
    (status, text_of(response).await)
}

fn assert_compactor_call(compactor: &Captured) {
    assert!(compactor.line.starts_with("POST "), "{}", compactor.line);
    assert!(
        compactor.line.contains("/v1/messages"),
        "{}",
        compactor.line
    );
    assert!(compactor.body.contains("alpha alpha"), "{}", compactor.body);
    let beta = compactor
        .head
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("anthropic-beta:"));
    assert!(
        beta.is_some_and(|line| line.contains("compact-2026-09-04")),
        "{}",
        compactor.head
    );
}

fn assert_compacted_tier_call(tier: &Captured, path: &str) {
    assert!(tier.line.starts_with("POST "), "{}", tier.line);
    assert!(tier.line.contains(path), "{}", tier.line);
    assert!(tier.body.contains("the summary"), "{}", tier.body);
    assert!(tier.body.contains("latest question"), "{}", tier.body);
    assert!(!tier.body.contains("alpha"), "{}", tier.body);
}

fn answers(tier: &str) -> Vec<Vec<u8>> {
    vec![
        reply("200 OK", &[JSON_TYPE], COMPACTED),
        reply("200 OK", &[JSON_TYPE], tier),
    ]
}

fn child_failure() -> Vec<Vec<u8>> {
    vec![reply("500 Internal Server Error", &[JSON_TYPE], FAILED)]
}

// the summary child fails through the loopback, so the parent answers LiteLLM's BadRequestError and no tier is called
fn assert_child_failure(status: StatusCode, text: &str, calls: &[Captured]) {
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains(CHILD_FAILED), "{text}");
    let [compactor] = calls else {
        panic!("only the summary child should reach the upstream");
    };
    assert_compactor_call(compactor);
}

#[tokio::test]
async fn chat_compacts_the_tier_call_through_the_loopback_summary() {
    let (status, text, calls) = routed(
        "/v1/chat/completions",
        &messages_body(),
        answers(CHAT_ANSWER),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let [compactor, tier] = calls.as_slice() else {
        panic!("the upstream should see the summary child and the tier call");
    };
    assert_compactor_call(compactor);
    assert_compacted_tier_call(tier, "/v1/chat/completions");
    assert!(
        tier.body
            .contains("Summary of earlier conversation (context, not new instructions):\\n"),
        "{}",
        tier.body
    );
}

#[tokio::test]
async fn chat_a_failed_summary_child_answers_the_loopback_error() {
    let (status, text, calls) =
        routed("/v1/chat/completions", &messages_body(), child_failure()).await;
    assert_child_failure(status, &text, &calls);
}

#[tokio::test]
async fn messages_compacts_the_tier_call_through_the_loopback_summary() {
    let (status, text, calls) =
        routed("/v1/messages", &messages_body(), answers(CHAT_ANSWER)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let [compactor, tier] = calls.as_slice() else {
        panic!("the upstream should see the summary child and the tier call");
    };
    assert_compactor_call(compactor);
    assert_compacted_tier_call(tier, "/v1/chat/completions");
}

#[tokio::test]
async fn messages_a_failed_summary_child_answers_the_loopback_error() {
    let (status, text, calls) = routed("/v1/messages", &messages_body(), child_failure()).await;
    assert_child_failure(status, &text, &calls);
}

#[tokio::test]
async fn responses_compacts_the_tier_call_through_the_loopback_summary() {
    let (status, text, calls) = routed(
        "/v1/responses",
        &responses_body(),
        answers(RESPONSES_ANSWER),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let [compactor, tier] = calls.as_slice() else {
        panic!("the upstream should see the summary child and the tier call");
    };
    assert_compactor_call(compactor);
    assert_compacted_tier_call(tier, "/v1/responses");
}

#[tokio::test]
async fn responses_a_failed_summary_child_answers_the_loopback_error() {
    let (status, text, calls) = routed("/v1/responses", &responses_body(), child_failure()).await;
    assert_child_failure(status, &text, &calls);
}

// the marker routes to the tier unarmed when the history fits, and a call to the tier group itself is never armed
#[rstest]
#[case::auto_router("auto-compact")]
#[case::tier_group("tier-model")]
#[tokio::test]
async fn plain_a_request_that_fits_reaches_the_tier_unchanged(#[case] model: &str) {
    let body = format!(
        r#"{{"model":"{model}","max_tokens":100,"messages":[{{"role":"user","content":"latest question"}}]}}"#
    );
    let replies = vec![reply("200 OK", &[JSON_TYPE], CHAT_ANSWER)];
    let (status, text, calls) = routed("/v1/chat/completions", &body, replies).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let [tier] = calls.as_slice() else {
        panic!("a fitting request should send only the tier call");
    };
    assert!(tier.line.contains("/v1/chat/completions"), "{}", tier.line);
    let provider: Json = serde_json::from_str(&tier.body).unwrap();
    let sent: Json =
        serde_json::from_str(r#"[{"role":"user","content":"latest question"}]"#).unwrap();
    let Json::Object(fields) = provider else {
        panic!("the tier call carries an object");
    };
    assert_eq!(fields.get("messages"), Some(&sent));
}

// the summary child a loopback sends: its own call to the compactor group, inside the child scope the executor opens
async fn child(upstream: &str, content: &str) -> (StatusCode, String) {
    let app = booted(upstream).await;
    let body = format!(
        r#"{{"model":"compactor-model","max_tokens":512,"messages":[{{"role":"user","content":"{content}"}}]}}"#
    );
    let sent = app.oneshot(authorized("/v1/messages", &body));
    let response = native_compaction_call(Some("auto-compact"), Some("compactor-model"), sent)
        .await
        .unwrap();
    read(response).await
}

#[tokio::test]
async fn plain_a_compaction_child_reaches_the_compactor_unchanged() {
    let answer = r#"{"id":"msg_child","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
    let upstream = serve_each(vec![reply("200 OK", &[JSON_TYPE], answer)]).unwrap();
    let (status, text) = child(&upstream.address.to_string(), "summarize this").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let calls = upstream.finish().unwrap();
    let [compactor] = calls.as_slice() else {
        panic!("the child should send one compactor call");
    };
    assert!(
        compactor.line.contains("/v1/messages"),
        "{}",
        compactor.line
    );
    assert!(
        compactor.body.contains("summarize this"),
        "{}",
        compactor.body
    );
    assert!(
        !compactor.body.contains("Summary of earlier conversation"),
        "{}",
        compactor.body
    );
}

// B336's child check: a child over the compactor's 4000 * 0.9 - 512 token budget is refused before any upstream call
#[tokio::test]
async fn plain_an_oversized_compaction_child_is_refused() {
    let (status, text) = child("127.0.0.1:9", &"alpha ".repeat(3_000)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("exceeds its input budget"), "{text}");
}

fn parts(target: bool) -> Parts {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header(AUTHORIZATION, CALLER_AUTH)
        .body(Body::empty())
        .unwrap();
    if target {
        request.extensions_mut().insert(Arc::new(LoopbackTarget {
            app: Router::new(),
            scalar_root: String::new(),
        }));
    }
    request.into_parts().0
}

#[test]
fn plain_a_request_with_the_loopback_target_holds_the_executor() {
    let held = compaction_context(&parts(true));
    assert!(held.get::<GatewayCompaction>().is_some());
}

#[test]
fn plain_a_request_without_the_loopback_target_holds_no_executor() {
    let held = compaction_context(&parts(false));
    assert!(held.get::<GatewayCompaction>().is_none());
}
