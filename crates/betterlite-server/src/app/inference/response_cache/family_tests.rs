#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Extension, State};
use axum::http::header::{CONTENT_TYPE, HOST};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use crate::api::rerank_routes::routes as rerank_routes;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::cache_settings_update::manager::{CacheParams, CacheReinit as _};
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app, posted};
use crate::routes::rerank::routes as routed_rerank;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const CACHE_KEY: &str = "x-litellm-cache-key";
const JSON: &str = "application/json";
const EVENTS: &str = "text/event-stream";
const TEXT_MODEL: &str = "openai/gpt-3.5-turbo-instruct";
const TEXT: &str = r#"{"model":"routed","prompt":"Say hello."}"#;
const TEXT_NO_CACHE: &str = r#"{"model":"routed","prompt":"Say hello.","cache":{"no-cache":true}}"#;
const TEXT_NO_STORE: &str = r#"{"model":"routed","prompt":"Say hello.","cache":{"no-store":true}}"#;
const TEXT_STREAM: &str = r#"{"model":"routed","prompt":"Say hello.","stream":true}"#;
const TEXT_ANSWER: &str = r#"{"id":"cmpl-cache","object":"text_completion","created":1700000000,"model":"gpt-3.5-turbo-instruct","choices":[{"text":" Cached hello.","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":3,"total_tokens":6}}"#;
const TEXT_EVENTS: &str = concat!(
    "data: {\"id\":\"cmpl-stream\",\"object\":\"text_completion\",\"created\":1700000000,\"model\":\"gpt-3.5-turbo-instruct\",\"choices\":[{\"text\":\"Cached\",\"index\":0,\"logprobs\":null,\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"cmpl-stream\",\"object\":\"text_completion\",\"created\":1700000000,\"model\":\"gpt-3.5-turbo-instruct\",\"choices\":[{\"text\":\"Text\",\"index\":0,\"logprobs\":null,\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"cmpl-stream\",\"object\":\"text_completion\",\"created\":1700000000,\"model\":\"gpt-3.5-turbo-instruct\",\"choices\":[{\"text\":\"\",\"index\":0,\"logprobs\":null,\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);
// the provider writes its call count over CALL, so each fresh answer scores the first document apart
const RERANK_ANSWER: &str = r#"{"id":"provider-id","results":[{"index":1,"relevance_score":0.CALL,"document":{"text":"b"}},{"index":0,"relevance_score":0.9}],"usage":{"total_tokens":5}}"#;
const TRANSCRIPT: &str = r#"{"text":"Cached hello."}"#;
const BOUNDARY: &str = "cache-family-boundary";
const NO_CACHE: &str = r#","cache":{"no-cache":true}"#;
const NO_STORE: &str = r#","cache":{"no-store":true}"#;
const CALLER_KEY: &str = r#","cache_key":"caller-key""#;
const NOT_CACHING: &str = r#","caching":false"#;
const GROUP: Option<&str> = Some("reranker");
const OTHER_GROUP: Option<&str> = Some("other-reranker");

// a provider that answers every request with one reply, numbered by its call, and keeps each request body
#[derive(Clone)]
struct Provider {
    content_type: &'static str,
    reply: &'static str,
    sent: Arc<Mutex<Vec<Bytes>>>,
}

async fn recorded(State(provider): State<Provider>, body: Bytes) -> Response {
    let mut sent = provider.sent.lock().unwrap();
    sent.push(body);
    let reply = provider.reply.replace("CALL", &sent.len().to_string());
    ([(CONTENT_TYPE, provider.content_type)], reply).into_response()
}

// a booted gateway with an in-memory response cache, a router that caches responses, and its recording provider
struct Gateway {
    app: Router,
    state: Arc<ServerState>,
    address: SocketAddr,
    sent: Arc<Mutex<Vec<Bytes>>>,
    _provider: JoinSet<()>,
}

async fn boot(model: &str, content_type: &'static str, reply: &'static str) -> Gateway {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let provider = Provider {
        content_type,
        reply,
        sent: Arc::clone(&sent),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut serving = JoinSet::new();
    let recording = Router::new().fallback(recorded).with_state(provider);
    serving.spawn(async move { axum::serve(listener, recording).await.unwrap() });
    let (app, state, _logging) = hooked_app(model, address, "").await;
    cache_on(&state);
    Gateway {
        app,
        state,
        address,
        sent,
        _provider: serving,
    }
}

// litellm.cache set to a local cache, then the router boot that turns cache_responses on once it is set
fn cache_on(state: &ServerState) {
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    state.shared.cache_reinit.init_cache(&params).unwrap();
    let router = &state.shared.router;
    let installed = router.install_from_config(&state.config, true, RouterConstruction::default());
    assert!(installed.unwrap());
}

// the no-router branch over the booted gateway, or the production routes mounted after the router boot, as the lifespan orders them
async fn rerank_gateway(routed: bool) -> Gateway {
    let mut gateway = boot(TEXT_MODEL, JSON, RERANK_ANSWER).await;
    let routes = if routed {
        let deployment = format!(
            "    litellm_params:\n      model: hosted_vllm/rerank-model\n      api_key: sk-test\n      api_base: http://{}\n",
            gateway.address
        );
        let source = format!(
            "model_list:\n  - model_name: reranker\n{deployment}  - model_name: other-reranker\n{deployment}router_settings:\n  num_retries: 0\n"
        );
        // the loader joins a thread of its own, so it runs off the async worker
        let mut loading = JoinSet::new();
        let lookup = BTreeMap::new();
        let loader = ConfigLoader { lookup };
        loading.spawn_blocking(move || loader.load(&source));
        gateway.state = state_for(&loading.join_next().await.unwrap().unwrap().unwrap());
        cache_on(&gateway.state);
        routed_rerank(&gateway.state)
    } else {
        rerank_routes(&gateway.state, None)
    };
    gateway.app = routes.layer(Extension(master_caller()));
    gateway
}

impl Gateway {
    // one answer read whole, once the cache writes its call started have finished
    async fn send(&self, request: Request<Body>) -> (HeaderMap, String) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        let writes = &self.state.shared.cache_writes.tasks;
        writes.close();
        writes.wait().await;
        writes.reopen();
        (headers, body)
    }

    async fn text_hit(&self, body: &str) -> (HeaderMap, String) {
        let seen = Arc::new(SeenSuccesses::default());
        record_successes(&self.state, &seen);
        let hit = self.send(posted("/v1/completions", body)).await;
        drain_tasks(&self.state).await;
        let logged = seen.logged();
        assert_eq!(logged.len(), 1);
        assert_eq!(logged[0].cache_hit, Some(true));
        hit
    }

    fn sent_bodies(&self) -> Vec<String> {
        let sent = self.sent.lock().unwrap();
        let bodies = sent.iter().map(|body| String::from_utf8(body.to_vec()));
        bodies.map(Result::unwrap).collect()
    }

    fn rerank(&self, group: Option<&str>, extra: &str) -> Request<Body> {
        let base = format!("http://{}/v1/rerank", self.address);
        let direct = format!(r#""hosted_vllm/rerank-model","api_base":"{base}""#);
        let target = group.map_or(direct, |name| format!(r#""{name}""#));
        let body = format!(r#"{{"model":{target},"query":"q","documents":["a","b"]{extra}}}"#);
        let mut request = posted("/v1/rerank", &body);
        let host = HeaderValue::from_static("proxy.local");
        request.headers_mut().insert(HOST, host);
        request
    }
}

fn upload(name: &str, audio: &str) -> Request<Body> {
    let file = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: audio/wav\r\n\r\n{audio}\r\n"
    );
    let model = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nrouted\r\n--{BOUNDARY}--\r\n"
    );
    let media = format!("multipart/form-data; boundary={BOUNDARY}");
    Request::post("/v1/audio/transcriptions")
        .header(CONTENT_TYPE, media)
        .body(Body::from(format!("{file}{model}")))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn text_repeat_hits_the_cache() {
    let gateway = boot(TEXT_MODEL, JSON, TEXT_ANSWER).await;
    let (first, missed) = gateway.send(posted("/v1/completions", TEXT)).await;
    let (second, hit) = gateway.text_hit(TEXT).await;
    assert_eq!(gateway.sent_bodies().len(), 1);
    assert!(!first.contains_key(CACHE_KEY));
    assert!(!second[CACHE_KEY].is_empty());
    let hit_answer: JsonValue = serde_json::from_str(&hit).unwrap();
    let missed_answer: JsonValue = serde_json::from_str(&missed).unwrap();
    assert_eq!(hit_answer["choices"], missed_answer["choices"]);
    assert!(hit.contains(r#""model":"routed""#), "{hit}");
}

#[rstest]
#[case::no_cache(TEXT, TEXT_NO_CACHE)]
#[case::no_store(TEXT_NO_STORE, TEXT)]
#[tokio::test(flavor = "multi_thread")]
async fn text_controls_go_upstream(#[case] first: &str, #[case] second: &str) {
    let gateway = boot(TEXT_MODEL, JSON, TEXT_ANSWER).await;
    gateway.send(posted("/v1/completions", first)).await;
    let (headers, _body) = gateway.send(posted("/v1/completions", second)).await;
    assert!(!headers.contains_key(CACHE_KEY));
    let sent = gateway.sent_bodies();
    assert_eq!(sent.len(), 2);
    assert!(!sent.concat().contains(r#""cache""#), "{sent:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn text_stream_replays_as_sse() {
    let gateway = boot(TEXT_MODEL, EVENTS, TEXT_EVENTS).await;
    let (first, streamed) = gateway.send(posted("/v1/completions", TEXT_STREAM)).await;
    assert!(!first.contains_key(CACHE_KEY));
    assert!(streamed.contains(r#""text":"Text""#), "{streamed}");
    let (second, replayed) = gateway.text_hit(TEXT_STREAM).await;
    assert_eq!(gateway.sent_bodies().len(), 1);
    assert!(!second[CACHE_KEY].is_empty());
    // the cache stored the answer assembled from every chunk, replayed as the chat deltas LiteLLM sends
    assert!(replayed.starts_with("data: {"), "{replayed}");
    assert!(replayed.contains(r#""content":"CachedText""#), "{replayed}");
    assert!(replayed.contains("chat.completion.chunk"), "{replayed}");
    assert!(replayed.ends_with("data: [DONE]\n\n"), "{replayed}");
}

// each step returns the answer of the provider call it names, from the cache when that call came first; the key reads metadata.model_group
#[rstest]
#[case::repeat(None, None, ["", "", ""], [1, 1, 1])]
#[case::no_cache(None, None, ["", NO_CACHE, ""], [1, 2, 2])]
#[case::no_store(None, None, [NO_STORE, "", NO_STORE], [1, 2, 2])]
#[case::not_caching(None, None, ["", NOT_CACHING, ""], [1, 2, 2])]
#[case::caller_key(None, None, [CALLER_KEY, CALLER_KEY, ""], [1, 1, 2])]
#[case::routed_no_cache(GROUP, GROUP, ["", NO_CACHE, ""], [1, 2, 2])]
#[case::routed_no_store(GROUP, GROUP, [NO_STORE, "", NO_STORE], [1, 2, 2])]
#[case::routed_not_caching(GROUP, GROUP, ["", NOT_CACHING, ""], [1, 2, 2])]
#[case::routed_caller_key(GROUP, OTHER_GROUP, [CALLER_KEY, CALLER_KEY, ""], [1, 1, 2])]
#[case::other_group(GROUP, OTHER_GROUP, ["", "", ""], [1, 2, 1])]
#[tokio::test(flavor = "multi_thread")]
async fn rerank_calls_follow_the_cache(
    #[case] group: Option<&str>,
    #[case] second_group: Option<&str>,
    #[case] extras: [&str; 3],
    #[case] calls: [usize; 3],
) {
    let gateway = rerank_gateway(group.is_some()).await;
    let mut answered = 0;
    let steps = [group, second_group, group].into_iter().zip(extras);
    for ((step_group, extra), call) in steps.zip(calls) {
        let (headers, body) = gateway.send(gateway.rerank(step_group, extra)).await;
        let score = format!(r#""relevance_score":0.{call}"#);
        assert!(body.contains(&score), "{body}");
        let hit = call <= answered;
        answered = answered.max(call);
        assert_eq!(headers.contains_key(CACHE_KEY), hit, "{headers:?}");
        assert!(!hit || extra != CALLER_KEY || headers[CACHE_KEY] == "caller-key");
        if hit && group.is_some() {
            // a routed hit runs update_response_metadata: the deployment's base, no cost and the timings
            let base = format!("http://{}", gateway.address);
            assert_eq!(headers["x-litellm-model-api-base"], base.as_str());
            assert_eq!(headers["x-litellm-response-cost"], "0.0");
            assert!(headers.contains_key("x-litellm-overhead-duration-ms"));
            assert!(headers.contains_key("x-litellm-callback-duration-ms"));
        }
    }
    let sent = gateway.sent_bodies();
    assert_eq!(sent.len(), answered);
    // cache, cache_key and caching stay at the gateway
    assert!(!sent.concat().contains(r#""cach"#), "{sent:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_key_follows_the_bytes() {
    let gateway = boot("openai/whisper-1", JSON, TRANSCRIPT).await;
    let (first, _missed) = gateway.send(upload("audio.wav", "RIFF-first")).await;
    let (other, _bytes) = gateway.send(upload("audio.wav", "RIFF-other")).await;
    // two recordings under one name are two entries, and the first recording under another name hits
    assert!(!first.contains_key(CACHE_KEY) && !other.contains_key(CACHE_KEY));
    assert_eq!(gateway.sent_bodies().len(), 2);
    let (renamed, hit) = gateway.send(upload("renamed.wav", "RIFF-first")).await;
    assert_eq!(gateway.sent_bodies().len(), 2);
    assert!(!renamed[CACHE_KEY].is_empty());
    let hit_answer: JsonValue = serde_json::from_str(&hit).unwrap();
    assert_eq!(hit_answer["text"], "Cached hello.");
}
