#![cfg(test)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, PoisonError};
use std::thread::{self, JoinHandle};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_cache::cache_key::value::KeyValue;
use betterlite_cache::write_completion::tracker::CacheWriteTracker;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::{Request as UpstreamRequest, read_request};
use betterlite_openai::openai_base_config::Object as JsonMap;
use tower::ServiceExt as _;

use crate::app::inference::response_cache::kwargs::generic_kwargs;
use crate::app::inference::response_cache::tests::{deployment, memory_cache};
use crate::routes::router;
use crate::routes::tests::state_for;

const RESPONSE: &str = r#"{"id":"resp_cached","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o-mini","output":[{"type":"message","id":"msg_cached","status":"completed","role":"assistant","content":[{"type":"output_text","text":"Cached hello.","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}"#;
const MESSAGE: &str = r#"{"id":"msg_cached","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"Cached hello."}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":2}}"#;
const RESPONSES_BODY: &str = r#"{"model":"cached-responses","input":"Say hello."}"#;
const MESSAGES_BODY: &str = r#"{"model":"cached-messages","max_tokens":16,"messages":[{"role":"user","content":"Say hello."}]}"#;
const CACHE_KEY: &str = "x-litellm-cache-key";

// the provider: each connection gets the next scripted reply, and every request it read is kept
struct Upstream {
    address: SocketAddr,
    served: JoinHandle<Vec<UpstreamRequest>>,
}

fn upstream(bodies: &[&str]) -> Upstream {
    let json = [("content-type", "application/json")];
    let replies: Vec<Vec<u8>> = bodies
        .iter()
        .map(|body| reply("200 OK", &json, body))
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

// a route set over one in-memory cache, and the tracker its writes run on, which a test waits on before the next call
struct Cached {
    router: Router,
    writes: Arc<CacheWriteTracker>,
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
    *state
        .shared
        .response_cache
        .held
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(memory_cache());
    let writes = Arc::clone(&state.shared.cache_writes);
    let routes = router(state, Router::new(), Router::new());
    Cached {
        router: routes,
        writes,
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

#[tokio::test]
async fn responses_repeat_is_a_hit() {
    let provider = upstream(&[RESPONSE]);
    let routes = responses_router(provider.address);
    let first = send(&routes, "/v1/responses", RESPONSES_BODY).await;
    assert_eq!(first.status(), StatusCode::OK);
    routes.writes.wait_idle().await;
    assert!(!first.headers().contains_key(CACHE_KEY));
    assert_body(first, "Cached hello.").await;
    let second = send(&routes, "/v1/responses", RESPONSES_BODY).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert!(second.headers().contains_key(CACHE_KEY));
    assert_body(second, "Cached hello.").await;
    assert_eq!(provider.finish().len(), 1);
}

#[tokio::test]
async fn responses_no_store_not_saved() {
    let provider = upstream(&[RESPONSE, RESPONSE]);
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

#[tokio::test]
async fn messages_repeat_is_a_hit() {
    let provider = upstream(&[MESSAGE]);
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

#[tokio::test]
async fn messages_no_cache_is_a_miss() {
    let provider = upstream(&[MESSAGE, MESSAGE]);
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

#[test]
fn responses_keys_by_deployment() {
    let data: JsonMap = serde_json::from_str(r#"{"model":"cached-group","input":"hi","litellm_metadata":{"model_group":"cached-group"}}"#).unwrap();
    let mut other = deployment();
    other.litellm_model = "openai/other".to_owned();
    let first = generic_kwargs(&deployment(), &data, None, false).unwrap();
    let second = generic_kwargs(&other, &data, None, false).unwrap();
    assert_eq!(
        first.get("model"),
        Some(&KeyValue::String("openai/up".to_owned()))
    );
    assert_eq!(
        second.get("model"),
        Some(&KeyValue::String("openai/other".to_owned()))
    );
    assert!(!first.contains_key("metadata"));
    let names: Vec<&str> = first.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        ["model", "api_base", "caching", "input", "litellm_metadata"]
    );
}
