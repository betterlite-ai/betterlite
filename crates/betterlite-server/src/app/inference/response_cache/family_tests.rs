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
const RERANK_ANSWER: &str = r#"{"id":"provider-id","results":[{"index":1,"relevance_score":0.2,"document":{"text":"b"}},{"index":0,"relevance_score":0.9}],"usage":{"total_tokens":5}}"#;
const TRANSCRIPT: &str = r#"{"text":"Cached hello."}"#;
const BOUNDARY: &str = "cache-family-boundary";
const NO_CACHE: &str = r#","cache":{"no-cache":true}"#;
const NO_STORE: &str = r#","cache":{"no-store":true}"#;

// a provider that answers every request with one reply and keeps each request body
#[derive(Clone)]
struct Provider {
    content_type: &'static str,
    reply: &'static str,
    sent: Arc<Mutex<Vec<Bytes>>>,
}

async fn recorded(State(provider): State<Provider>, body: Bytes) -> Response {
    provider.sent.lock().unwrap().push(body);
    ([(CONTENT_TYPE, provider.content_type)], provider.reply).into_response()
}

// a booted gateway with an in-memory response cache, a router that caches responses, and its recording provider
struct Gateway {
    app: Router,
    state: Arc<ServerState>,
    address: SocketAddr,
    sent: Arc<Mutex<Vec<Bytes>>>,
    _provider: JoinSet<()>,
}

async fn upstream(
    content_type: &'static str,
    reply: &'static str,
) -> (SocketAddr, Arc<Mutex<Vec<Bytes>>>, JoinSet<()>) {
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
    (address, sent, serving)
}

// litellm.cache set to a local cache, then the router boot that turns cache_responses on once it is set
fn cache_on(state: &ServerState) {
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    state.shared.cache_reinit.init_cache(&params).unwrap();
    let construction = RouterConstruction::default();
    let router = &state.shared.router;
    assert!(
        router
            .install_from_config(&state.config, true, construction)
            .unwrap()
    );
}

async fn boot(model: &str, content_type: &'static str, reply: &'static str) -> Gateway {
    let (address, sent, serving) = upstream(content_type, reply).await;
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

// the no-router branch over the booted gateway, or the production routes mounted after the router boot, as the lifespan orders them
async fn rerank_gateway(routed: bool) -> Gateway {
    if !routed {
        let mut gateway = boot(TEXT_MODEL, JSON, RERANK_ANSWER).await;
        let routes = rerank_routes(&gateway.state, None);
        gateway.app = routes.layer(Extension(master_caller()));
        return gateway;
    }
    let (address, sent, serving) = upstream(JSON, RERANK_ANSWER).await;
    let source = format!(
        "model_list:\n  - model_name: reranker\n    litellm_params:\n      model: hosted_vllm/rerank-model\n      api_key: sk-test\n      api_base: http://{address}\n  - model_name: other-reranker\n    litellm_params:\n      model: hosted_vllm/rerank-model\n      api_key: sk-test\n      api_base: http://{address}\nrouter_settings:\n  num_retries: 0\n"
    );
    let lookup = BTreeMap::new();
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let state = state_for(&config);
    cache_on(&state);
    let app = routed_rerank(&state).layer(Extension(master_caller()));
    Gateway {
        app,
        state,
        address,
        sent,
        _provider: serving,
    }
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

    // without a router the body names the provider model and its base, with one it names the model group
    fn rerank(&self, group: Option<&str>, extra: &str) -> Request<Body> {
        let target = if let Some(name) = group {
            format!(r#""model":"{name}""#)
        } else {
            let base = format!("http://{}/v1/rerank", self.address);
            format!(r#""model":"hosted_vllm/rerank-model","api_base":"{base}""#)
        };
        let body = format!(r#"{{{target},"query":"q","documents":["a","b"]{extra}}}"#);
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
    // the cache controls stay at the gateway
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

#[rstest]
#[case::repeat(false, "", "", 1)]
#[case::no_cache(false, "", NO_CACHE, 2)]
#[case::no_store(false, NO_STORE, "", 2)]
#[case::routed_repeat(true, "", "", 1)]
#[case::routed_no_cache(true, "", NO_CACHE, 2)]
#[case::routed_no_store(true, NO_STORE, "", 2)]
#[tokio::test(flavor = "multi_thread")]
async fn rerank_second_call(
    #[case] routed: bool,
    #[case] first_extra: &str,
    #[case] second_extra: &str,
    #[case] calls: usize,
) {
    let gateway = rerank_gateway(routed).await;
    let group = routed.then_some("reranker");
    let (first, missed) = gateway.send(gateway.rerank(group, first_extra)).await;
    let (second, answered) = gateway.send(gateway.rerank(group, second_extra)).await;
    let sent = gateway.sent_bodies();
    assert_eq!(sent.len(), calls);
    assert!(!first.contains_key(CACHE_KEY));
    assert_eq!(second.contains_key(CACHE_KEY), calls == 1);
    let answered_answer: JsonValue = serde_json::from_str(&answered).unwrap();
    let missed_answer: JsonValue = serde_json::from_str(&missed).unwrap();
    assert_eq!(answered_answer["results"], missed_answer["results"]);
    // the cache controls stay at the gateway
    assert!(!sent.concat().contains(r#""cache""#), "{sent:?}");
}

// the key reads metadata.model_group, so a second group over the same deployment model is its own entry
#[tokio::test(flavor = "multi_thread")]
async fn rerank_groups_key_apart() {
    let gateway = rerank_gateway(true).await;
    gateway.send(gateway.rerank(Some("reranker"), "")).await;
    let (other, _answer) = gateway
        .send(gateway.rerank(Some("other-reranker"), ""))
        .await;
    assert!(!other.contains_key(CACHE_KEY));
    assert_eq!(gateway.sent_bodies().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_key_follows_the_bytes() {
    let gateway = boot("openai/whisper-1", JSON, TRANSCRIPT).await;
    let (first, _missed) = gateway.send(upload("audio.wav", "RIFF-first")).await;
    let (other, _bytes) = gateway.send(upload("audio.wav", "RIFF-other")).await;
    // two recordings under one name are two entries, and the first recording under another name hits
    assert!(!first.contains_key(CACHE_KEY));
    assert!(!other.contains_key(CACHE_KEY));
    assert_eq!(gateway.sent_bodies().len(), 2);
    let (renamed, hit) = gateway.send(upload("renamed.wav", "RIFF-first")).await;
    assert_eq!(gateway.sent_bodies().len(), 2);
    assert!(!renamed[CACHE_KEY].is_empty());
    let hit_answer: JsonValue = serde_json::from_str(&hit).unwrap();
    assert_eq!(hit_answer["text"], "Cached hello.");
}
