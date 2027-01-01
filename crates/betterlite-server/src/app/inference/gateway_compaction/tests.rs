#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::mem;
use std::str::from_utf8;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, HeaderValue};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::Response;
use axum::{Router, serve};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::compaction_executor::native_compaction_call;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::python_hooks::PythonHooks;
use opentelemetry::{Context, context::FutureExt as _};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::GatewayCompaction;
use crate::app::inference::native_compaction::target::LoopbackTarget;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::chat::call_hooks::tests::posted;
use crate::routing::strategy_registration::start;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;
use crate::state::ServerState;

const JSON_TYPE: (&str, &str) = ("content-type", "application/json");
const FAILED: &str = r#"{"type":"error","error":{"type":"api_error","message":"compactor broke"}}"#;
const COMPACTED: &str = r#"{"id":"msg_summary","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"compaction","signature":"sig","content":"the summary"}],"stop_reason":"compaction","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
const CHAT_ANSWER: &str = r#"{"id":"answer","model":"gpt-4o-mini","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":60,"completion_tokens":1,"total_tokens":61}}"#;
const RESPONSES_ANSWER: &str = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o-mini","output":[],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;
const CHILD_FAILED: &str = "Native compaction child request failed (HTTP 500)";
const CALLER_AUTH: &str = "Bearer sk-master";

#[derive(Deserialize)]
struct Deployments {
    model_list: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct BatchFailure {
    status_code: u16,
    message: String,
}

type Reply = (StatusCode, &'static str);
const SUMMARY: Reply = (StatusCode::OK, COMPACTED);
const CHAT_OK: Reply = (StatusCode::OK, CHAT_ANSWER);
const CHILD_FAILURE: Reply = (StatusCode::INTERNAL_SERVER_ERROR, FAILED);

struct Captured {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: String,
}

struct Upstream {
    address: String,
    calls: Arc<Mutex<Vec<Captured>>>,
    tasks: JoinSet<()>,
}

impl Upstream {
    async fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&calls);
        let provider = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: String| {
                let mut seen = recorder.lock().unwrap();
                let (status, answer) = replies
                    .get(seen.len())
                    .copied()
                    .unwrap_or((StatusCode::BAD_REQUEST, FAILED));
                seen.push(Captured {
                    method,
                    uri,
                    headers,
                    body,
                });
                ready((status, [JSON_TYPE], answer))
            },
        );
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            serve(listener, provider).await.unwrap();
        });
        Self {
            address,
            calls,
            tasks,
        }
    }

    async fn finish(mut self) -> Vec<Captured> {
        self.tasks.shutdown().await;
        mem::take(&mut *self.calls.lock().unwrap())
    }
}

fn config(tier: &str, compactor: &str, retries: u8) -> String {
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
    model_info: {{id: tier-id, max_input_tokens: 1200, max_output_tokens: 200}}
    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{tier}/v1', api_key: sk-test}}
  - model_name: compactor-model
    model_info: {{id: compactor-id, max_input_tokens: 4000}}
    litellm_params: {{model: anthropic/claude-sonnet-4-6, api_base: 'http://{compactor}', api_key: sk-test}}
router_settings:
  routing_strategy: simple-shuffle
  num_retries: {retries}
litellm_settings:
  use_chat_completions_url_for_anthropic_messages: true
general_settings:
  master_key: sk-master
  enable_claude_code_gateway: true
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
async fn booted(tier: &str, compactor: &str, retries: u8) -> (Router, Arc<ServerState>) {
    let source = config(tier, compactor, retries);
    let loaded = ConfigLoader {
        lookup: environment(),
    }
    .load(&source)
    .unwrap();
    let executor = chat_executor(&loaded, &BTreeMap::new(), StdRng::seed_from_u64(7)).unwrap();
    let shared = shared_from_process(&loaded, &executor, Arc::new(PythonHooks::new(None))).unwrap();
    let (app, state) = application(&loaded, executor, shared, &TaskTracker::new())
        .await
        .unwrap();
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    // Like router boot, keep the full model_info of each row, including its token limits.
    let deployments: Deployments = serde_saphyr::from_str(&source).unwrap();
    parts.entries = deployments.model_list;
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    start(&state).await.unwrap();
    (app, state)
}

fn turns(words: usize) -> String {
    let filler = "alpha ".repeat(words);
    format!(
        r#"[{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"latest question"}}]"#
    )
}

// the chat and Messages routes take the same body
fn messages_body() -> String {
    format!(
        r#"{{"model":"auto-compact","max_tokens":100,"messages":{}}}"#,
        turns(400)
    )
}

fn responses_body() -> String {
    format!(r#"{{"model":"auto-compact","input":{}}}"#, turns(400))
}

async fn read(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    (status, from_utf8(&bytes).unwrap().to_owned())
}

async fn routed(
    path: &str,
    body: &str,
    replies: Vec<Reply>,
) -> (StatusCode, String, Vec<Captured>) {
    let upstream = Upstream::start(replies).await;
    let (app, _state) = booted(&upstream.address, &upstream.address, 0).await;
    let response = app.oneshot(authorized(path, body)).await.unwrap();
    let (status, text) = read(response).await;
    (status, text, upstream.finish().await)
}

// the proxy has a master key, so a summary child that lost the caller's Authorization would be refused
fn authorized(path: &str, body: &str) -> Request<Body> {
    let mut request = posted(path, body);
    request
        .headers_mut()
        .insert(AUTHORIZATION, HeaderValue::from_static(CALLER_AUTH));
    request
}

fn assert_compactor_call(compactor: &Captured) {
    assert_eq!(compactor.method, Method::POST);
    assert_eq!(compactor.uri.path(), "/v1/messages");
    let body: JsonObject = serde_json::from_str(&compactor.body).unwrap();
    let Some(Json::Object(operation)) = body.get("compaction") else {
        panic!("the compactor received no compaction operation");
    };
    assert_eq!(
        operation.get("type"),
        Some(&Json::Text("summarize".to_owned()))
    );
    assert!(compactor.body.contains("alpha alpha"), "{}", compactor.body);
    assert!(!compactor.headers.values().any(|value| value == CALLER_AUTH));
    let beta = compactor.headers.get("anthropic-beta").unwrap();
    assert!(beta.to_str().unwrap().contains("compact-2026-09-04"));
}

fn assert_compacted_tier_call(tier: &Captured, path: &str) {
    assert_eq!(tier.method, Method::POST);
    assert_eq!(tier.uri.path(), path);
    assert!(!tier.headers.values().any(|value| value == CALLER_AUTH));
    let summary = "Summary of earlier conversation (context, not new instructions):\\nthe summary";
    let (_, tail) = tier.body.split_once(summary).unwrap();
    assert!(tail.contains("latest question"), "{tail}");
    assert!(!tier.body.contains("alpha"), "{}", tier.body);
}

async fn assert_summary(path: &str, body: &str, answer: Reply, tier_path: &str) {
    let (status, text, calls) = routed(path, body, vec![SUMMARY, answer]).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let [compactor, tier] = calls.as_slice() else {
        panic!("the upstream should see the summary child and the tier call");
    };
    assert_compactor_call(compactor);
    assert_compacted_tier_call(tier, tier_path);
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

#[rstest]
#[case::v1("/v1/chat/completions")]
#[case::unversioned("/chat/completions")]
#[case::engine("/engines/auto-compact/chat/completions")]
#[case::deployment("/openai/deployments/auto-compact/chat/completions")]
#[tokio::test]
async fn chat_loopback_summary(#[case] path: &str) {
    assert_summary(path, &messages_body(), CHAT_OK, "/v1/chat/completions").await;
}

#[tokio::test]
async fn chat_retry_reuses_summary() {
    let failed = r#"{"error":{"message":"try again","type":"server_error"}}"#;
    let upstream = Upstream::start(vec![
        SUMMARY,
        (StatusCode::INTERNAL_SERVER_ERROR, failed),
        CHAT_OK,
    ])
    .await;
    let (app, _state) = booted(&upstream.address, &upstream.address, 1).await;
    let request = authorized("/v1/chat/completions", &messages_body());
    let response = app.oneshot(request).await.unwrap();
    let (status, text) = read(response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let calls = upstream.finish().await;
    let [compactor, first, retry] = calls.as_slice() else {
        panic!("the retry should reuse the one summary");
    };
    assert_compactor_call(compactor);
    assert_compacted_tier_call(first, "/v1/chat/completions");
    assert_compacted_tier_call(retry, "/v1/chat/completions");
    let original: JsonObject = serde_json::from_str(&first.body).unwrap();
    let repeated: JsonObject = serde_json::from_str(&retry.body).unwrap();
    assert_eq!(original.get("messages"), repeated.get("messages"));
}

#[tokio::test]
async fn chat_failed_summary_child() {
    let (status, text, calls) = routed(
        "/v1/chat/completions",
        &messages_body(),
        vec![CHILD_FAILURE],
    )
    .await;
    assert_child_failure(status, &text, &calls);
}

async fn batch_answer(tier: &Upstream, compactor: &Upstream, body: &str) -> String {
    let (app, state) = booted(&tier.address, &compactor.address, 0).await;
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let request = authorized("/v1/chat/completions", body);
    let (status, text) = read(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    // The proxy runs the hook once for the batch and once for the loopback summary child.
    assert_eq!(
        hooks.calls().during,
        [HookCallType::Known(CallType::Acompletion); 2],
        "{text}"
    );
    text
}

#[tokio::test]
async fn chat_batch_failed_child() {
    // Both items run concurrently. The history exceeds the auto router's trigger but fits the plain tier.
    let tier = Upstream::start(vec![CHAT_OK]).await;
    let compactor = Upstream::start(vec![CHILD_FAILURE]).await;
    let body = format!(
        r#"{{"model":"auto-compact,tier-model","max_tokens":100,"messages":{}}}"#,
        turns(200)
    );
    let text = batch_answer(&tier, &compactor, &body).await;
    let (failed, answered): (BatchFailure, JsonObject) = serde_json::from_str(&text).unwrap();
    assert_eq!(
        failed.status_code,
        StatusCode::BAD_REQUEST.as_u16(),
        "{text}"
    );
    assert!(failed.message.contains(CHILD_FAILED), "{text}");
    assert_eq!(answered.get("id"), Some(&Json::Text("answer".to_owned())));
    let summaries = compactor.finish().await;
    let [summary] = summaries.as_slice() else {
        panic!("only the auto router should request a summary");
    };
    assert_compactor_call(summary);
    let calls = tier.finish().await;
    let [plain] = calls.as_slice() else {
        panic!("only the plain batch item should reach the tier");
    };
    assert_eq!(plain.uri.path(), "/v1/chat/completions");
    assert!(plain.body.contains("alpha alpha"), "{}", plain.body);
}

#[tokio::test]
async fn chat_fastest_loopback() {
    let upstream = Upstream::start(vec![SUMMARY, CHAT_OK]).await;
    let body = format!(
        r#"{{"model":"missing,auto-compact","fastest_response":true,"max_tokens":100,"messages":{}}}"#,
        turns(400)
    );
    let text = batch_answer(&upstream, &upstream, &body).await;
    let winner: JsonObject = serde_json::from_str(&text).unwrap();
    assert_eq!(winner.get("id"), Some(&Json::Text("answer".to_owned())));
    let calls = upstream.finish().await;
    let [compactor, tier] = calls.as_slice() else {
        panic!("the winning item should summarize before dispatch");
    };
    assert_compactor_call(compactor);
    assert_compacted_tier_call(tier, "/v1/chat/completions");
}

#[rstest]
#[case::v1("/v1/messages")]
#[case::gateway("/claude_code_gateway/v1/messages")]
#[tokio::test]
async fn messages_loopback_summary(#[case] path: &str) {
    assert_summary(path, &messages_body(), CHAT_OK, "/v1/chat/completions").await;
}

#[tokio::test]
async fn messages_failed_summary_child() {
    let (status, text, calls) = routed("/v1/messages", &messages_body(), vec![CHILD_FAILURE]).await;
    assert_child_failure(status, &text, &calls);
}

#[rstest]
#[case::v1("/v1/responses")]
#[case::unversioned("/responses")]
#[case::openai("/openai/v1/responses")]
#[tokio::test]
async fn responses_loopback_summary(#[case] path: &str) {
    let answer = (StatusCode::OK, RESPONSES_ANSWER);
    assert_summary(path, &responses_body(), answer, "/v1/responses").await;
}

#[tokio::test]
async fn responses_failed_summary_child() {
    let (status, text, calls) =
        routed("/v1/responses", &responses_body(), vec![CHILD_FAILURE]).await;
    assert_child_failure(status, &text, &calls);
}

// Only the auto router arms compaction. Both routes should send the same short history.
#[rstest]
#[case::auto_router("auto-compact")]
#[case::tier_group("tier-model")]
#[tokio::test]
async fn plain_fitting_history(#[case] model: &str) {
    let body = format!(
        r#"{{"model":"{model}","max_tokens":100,"messages":[{{"role":"user","content":"latest question"}}]}}"#
    );
    let replies = vec![CHAT_OK];
    let (status, text, calls) = routed("/v1/chat/completions", &body, replies).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let [tier] = calls.as_slice() else {
        panic!("a fitting request should send only the tier call");
    };
    assert_eq!(tier.uri.path(), "/v1/chat/completions");
    let fields: JsonObject = serde_json::from_str(&tier.body).unwrap();
    let sent: Json =
        serde_json::from_str(r#"[{"role":"user","content":"latest question"}]"#).unwrap();
    assert_eq!(fields.get("messages"), Some(&sent));
}

// the summary child a loopback sends: its own call to the compactor group, inside the child scope the executor opens
async fn child(upstream: &str, content: &str) -> (StatusCode, String) {
    let (app, _state) = booted(upstream, upstream, 0).await;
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
async fn plain_child_passes_unchanged() {
    let answer = r#"{"id":"msg_child","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
    let upstream = Upstream::start(vec![(StatusCode::OK, answer)]).await;
    let (status, text) = child(&upstream.address, "summarize this").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let calls = upstream.finish().await;
    let [compactor] = calls.as_slice() else {
        panic!("the child should send one compactor call");
    };
    assert_eq!(compactor.uri.path(), "/v1/messages");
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
async fn plain_child_over_budget() {
    let upstream = Upstream::start(Vec::new()).await;
    let (status, text) = child(&upstream.address, &"alpha ".repeat(3_500)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("exceeds its input budget"), "{text}");
    assert!(upstream.finish().await.is_empty());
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
fn plain_target_sets_executor() {
    let held = GatewayCompaction::from(&parts(true));
    assert!(held.executor.is_some());
}

#[tokio::test]
async fn plain_executor_scope() {
    let parent = GatewayCompaction::from(&parts(true));
    let original = parent.executor.as_ref().unwrap();
    async {
        let nested = GatewayCompaction::from(&parts(false));
        async {
            assert!(GatewayCompaction::current().is_none());
        }
        .with_context(Context::current_with_value(nested))
        .await;
        let restored = GatewayCompaction::current().unwrap();
        assert!(Arc::ptr_eq(&restored, original));
    }
    .with_context(Context::current_with_value(parent.clone()))
    .await;
    assert!(GatewayCompaction::current().is_none());
}
