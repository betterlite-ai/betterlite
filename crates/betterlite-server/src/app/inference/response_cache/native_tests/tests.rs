#![cfg(test)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::{Request as UpstreamRequest, read_request};
use tokio::time::sleep;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::cache_settings_update::manager::CacheParams;
use crate::routes::router;
use crate::routes::tests::state_for;

const JSON: &str = "application/json";
const SSE: &str = "text/event-stream";
const RESPONSE: &str = r#"{"id":"resp_cached","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o-mini","output":[{"type":"message","id":"msg_cached","status":"completed","role":"assistant","content":[{"type":"output_text","text":"Cached hello.","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}"#;
const OTHER_RESPONSE: &str = r#"{"id":"resp_other","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_other","status":"completed","role":"assistant","content":[{"type":"output_text","text":"Other hello.","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}"#;
const RESPONSE_EVENTS: &str = concat!(
    "event: response.created\n",
    r#"data: {"type":"response.created","sequence_number":0,"response":{"id":"resp_cached","object":"response","created_at":1741476542,"status":"in_progress","model":"gpt-4o-mini","output":[],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto"}}"#,
    "\n\nevent: response.completed\n",
    r#"data: {"type":"response.completed","sequence_number":1,"response":{"id":"resp_cached","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o-mini","output":[{"type":"message","id":"msg_cached","status":"completed","role":"assistant","content":[{"type":"output_text","text":"Cached hello.","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}}"#,
    "\n\n",
);
const MESSAGE: &str = r#"{"id":"msg_cached","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"Cached hello."}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":2}}"#;
const MESSAGE_EVENTS: &str = concat!(
    "event: message_start\n",
    r#"data: {"type":"message_start","message":{"id":"msg_cached","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4-20250514","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":0}}}"#,
    "\n\nevent: content_block_start\n",
    r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    "\n\nevent: content_block_delta\n",
    r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Cached hello."}}"#,
    "\n\nevent: content_block_stop\n",
    r#"data: {"type":"content_block_stop","index":0}"#,
    "\n\nevent: message_delta\n",
    r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}"#,
    "\n\nevent: message_stop\n",
    r#"data: {"type":"message_stop"}"#,
    "\n\n",
);
const RESPONSES_BODY: &str = r#"{"model":"cached-responses","input":"Say hello."}"#;
const RESPONSES_STREAM_BODY: &str =
    r#"{"model":"cached-responses","input":"Say hello.","stream":true}"#;
const MESSAGES_BODY: &str = r#"{"model":"cached-messages","max_tokens":16,"messages":[{"role":"user","content":"Say hello."}]}"#;
const MESSAGES_STREAM_BODY: &str = r#"{"model":"cached-messages","max_tokens":16,"messages":[{"role":"user","content":"Say hello."}],"stream":true}"#;
const CACHE_KEY: &str = "x-litellm-cache-key";

// the provider: each connection gets the next scripted reply, and every request it read is kept
struct Upstream {
    address: SocketAddr,
    served: JoinHandle<Vec<UpstreamRequest>>,
}

fn upstream(content_type: &str, bodies: &[&str]) -> Upstream {
    let headers = [("content-type", content_type)];
    let replies: Vec<Vec<u8>> = bodies
        .iter()
        .map(|body| reply("200 OK", &headers, body))
        .collect();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let served = thread::Builder::new()
        .name("cache-upstream".to_owned())
        .spawn(move || answer_all(&listener, replies))
        .unwrap();
    Upstream { address, served }
}

fn answer_all(listener: &TcpListener, replies: Vec<Vec<u8>>) -> Vec<UpstreamRequest> {
    let mut requests = Vec::new();
    for answer in replies {
        let (mut stream, _peer) = listener.accept().unwrap();
        let Ok(request) = read_request(&mut stream) else {
            break;
        };
        stream.write_all(&answer).unwrap();
        requests.push(request);
    }
    requests
}

impl Upstream {
    // an empty connection ends a script the routes did not use up
    fn finish(self) -> Vec<UpstreamRequest> {
        drop(TcpStream::connect(self.address));
        self.served.join().unwrap()
    }
}

// a route set over the local cache /cache/settings opens, the tracker its writes run on, and the server tracker a stream's hooks spawn on
struct Cached {
    router: Router,
    writes: Arc<CacheWriteTracker>,
    hooks: TaskTracker,
}

fn cached_router(models: &str) -> Cached {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "model_list:\n{models}general_settings:\n  master_key: sk-test-master\n"
    ))
    .unwrap();
    let state = state_for(&config);
    // load_config gives the router cache_responses once a cache exists
    let construction = RouterConstruction::default();
    let router_built = state
        .shared
        .router
        .install_from_config(&config, true, construction);
    assert!(router_built.unwrap());
    let params: CacheParams = serde_json::from_str(r#"{"type": "local"}"#).unwrap();
    let opened = state.shared.cache_reinit.init_cache_usage(&params).unwrap();
    assert!(opened.is_none());
    let writes = Arc::clone(&state.shared.cache_writes);
    let hooks = state.shared.http.tracker.clone();
    let routes = router(state, Router::new(), Router::new());
    Cached {
        router: routes,
        writes,
        hooks,
    }
}

fn responses_router(address: SocketAddr) -> Cached {
    cached_router(&format!(
        "  - model_name: cached-responses\n    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{address}/v1', api_key: oracle-key, timeout: 5}}\n"
    ))
}

fn messages_router(address: SocketAddr) -> Cached {
    cached_router(&format!(
        "  - model_name: cached-messages\n    litellm_params: {{model: anthropic/claude-sonnet-4-20250514, api_base: 'http://{address}', api_key: oracle-key, timeout: 5}}\n"
    ))
}

async fn send(routes: &Cached, path: &str, body: &str) -> Response {
    let request = Request::post(path)
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    routes.router.clone().oneshot(request).await.unwrap()
}

async fn assert_body(response: Response, expected: &str) {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains(expected), "{body}");
}

// B926's hook writes from a task the stream spawns on the server tracker, which also keeps the server's own waiters, so the test waits for its count to fall back
async fn settle(routes: &Cached, idle: usize) {
    for _ in 0_u32..500 {
        if routes.hooks.len() <= idle {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    routes.writes.wait_idle().await;
}

// the shuffle picks either deployment, so the group is called until two misses have reached the providers
async fn miss_twice(routes: &Cached, body: &str) -> usize {
    let mut misses = 0_usize;
    for _ in 0_u32..64 {
        let answer = send(routes, "/v1/responses", body).await;
        assert_eq!(answer.status(), StatusCode::OK);
        routes.writes.wait_idle().await;
        if !answer.headers().contains_key(CACHE_KEY) {
            misses = misses.saturating_add(1);
        }
        if misses == 2 {
            break;
        }
    }
    misses
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_repeat_is_a_hit() {
    let provider = upstream(JSON, &[RESPONSE]);
    let routes = responses_router(provider.address);
    let first = send(&routes, "/v1/responses", RESPONSES_BODY).await;
    assert_eq!(first.status(), StatusCode::OK);
    routes.writes.wait_idle().await;
    assert!(!first.headers().contains_key(CACHE_KEY));
    assert_body(first, "Cached hello.").await;
    let second = send(&routes, "/openai/v1/responses", RESPONSES_BODY).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert!(second.headers().contains_key(CACHE_KEY));
    assert_body(second, "Cached hello.").await;
    assert_eq!(provider.finish().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_no_store_not_saved() {
    let provider = upstream(JSON, &[RESPONSE, RESPONSE]);
    let routes = responses_router(provider.address);
    let unstored = r#"{"model":"cached-responses","input":"Say hello.","cache":{"no-store":true}}"#;
    let first = send(&routes, "/v1/responses", unstored).await;
    assert_eq!(first.status(), StatusCode::OK);
    routes.writes.wait_idle().await;
    let second = send(&routes, "/v1/responses", RESPONSES_BODY).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert!(!second.headers().contains_key(CACHE_KEY));
    assert_eq!(provider.finish().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_stream_replays_the_completed_response() {
    let provider = upstream(SSE, &[RESPONSE_EVENTS]);
    let routes = responses_router(provider.address);
    let idle = routes.hooks.len();
    let first = send(&routes, "/v1/responses", RESPONSES_STREAM_BODY).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert!(!first.headers().contains_key(CACHE_KEY));
    assert_body(first, "response.completed").await;
    settle(&routes, idle).await;
    let second = send(&routes, "/v1/responses", RESPONSES_STREAM_BODY).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert!(second.headers().contains_key(CACHE_KEY));
    let bytes = to_bytes(second.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains("response.output_text.delta"), "{body}");
    assert!(body.contains("response.completed"), "{body}");
    assert_eq!(provider.finish().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_deployments_keep_their_own_entries() {
    let first = upstream(JSON, &[RESPONSE]);
    let second = upstream(JSON, &[OTHER_RESPONSE]);
    let routes = cached_router(&format!(
        "  - model_name: cached-group\n    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{}/v1', api_key: oracle-key, timeout: 5}}\n  - model_name: cached-group\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: oracle-key, timeout: 5}}\n",
        first.address, second.address
    ));
    let grouped = r#"{"model":"cached-group","input":"Say hello."}"#;
    assert_eq!(miss_twice(&routes, grouped).await, 2);
    assert_eq!(first.finish().len(), 1);
    assert_eq!(second.finish().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_repeat_is_a_hit() {
    let provider = upstream(JSON, &[MESSAGE]);
    let routes = messages_router(provider.address);
    let first = send(&routes, "/v1/messages", MESSAGES_BODY).await;
    assert_eq!(first.status(), StatusCode::OK);
    routes.writes.wait_idle().await;
    assert!(!first.headers().contains_key(CACHE_KEY));
    let second = send(&routes, "/v1/messages", MESSAGES_BODY).await;
    assert_eq!(second.status(), StatusCode::OK);
    // the stored dict has no _hidden_params, so LiteLLM stamps no key on a Messages hit
    assert!(!second.headers().contains_key(CACHE_KEY));
    assert_body(second, "msg_cached").await;
    assert_eq!(provider.finish().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_no_cache_is_a_miss() {
    let provider = upstream(JSON, &[MESSAGE, MESSAGE]);
    let routes = messages_router(provider.address);
    let first = send(&routes, "/v1/messages", MESSAGES_BODY).await;
    assert_eq!(first.status(), StatusCode::OK);
    routes.writes.wait_idle().await;
    let uncached = r#"{"model":"cached-messages","max_tokens":16,"messages":[{"role":"user","content":"Say hello."}],"cache":{"no-cache":true}}"#;
    let second = send(&routes, "/v1/messages", uncached).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert!(!second.headers().contains_key(CACHE_KEY));
    let sent = provider.finish();
    assert_eq!(sent.len(), 2);
    // requested_optional_params keeps only the Messages fields, so the cache control never reaches the provider
    assert!(!sent[1].body.contains("no-cache"), "{}", sent[1].body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_stream_replays_the_cached_events() {
    let provider = upstream(SSE, &[MESSAGE_EVENTS]);
    let routes = messages_router(provider.address);
    let first = send(&routes, "/v1/messages", MESSAGES_STREAM_BODY).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert!(!first.headers().contains_key(CACHE_KEY));
    assert_body(first, "event: message_stop").await;
    routes.writes.wait_idle().await;
    let second = send(&routes, "/v1/messages", MESSAGES_STREAM_BODY).await;
    assert_eq!(second.status(), StatusCode::OK);
    // the cached stream keeps _hidden_params, so the handler's key is stamped on it
    assert!(second.headers().contains_key(CACHE_KEY));
    assert_body(second, "Cached hello.").await;
    assert_eq!(provider.finish().len(), 1);
}
