#![cfg(test)]

mod tests;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::serve;
use betterlite_cache::backend::{CacheBackend, CacheResult, Ttl};
use betterlite_cache::configuration::cache::Backend;
use betterlite_cache::envelope::RESPONSE_FIELD;
use betterlite_cache::types::cache_type::LiteLlmCacheType;
use betterlite_cache::types::call_type::CachingSupportedCallType as Supported;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_core::api::response_id_codecs::response::decode_previous_response_id;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_sdk::call_setup::RequestMap;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::facade::SlotBackend;
use super::tests::{cache_over, chat_dict, memory_cache};
use crate::cache_routes::live::LiveCache;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const KEY: &str = "x-litellm-cache-key";
const SSE: &str = "text/event-stream";
const JSON: &str = "application/json";
const OPENAI: &str = "openai/gpt-4o-mini";
const ANTHROPIC: &str = "anthropic/claude-sonnet-4-20250514";
const RESPONSE: &str = r#"{"id":"resp_first","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o-mini","output":[],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}"#;
const MESSAGE: &str = r#"{"id":"msg_first","type":"message","role":"assistant","model":"claude-sonnet-4-20250514","content":[{"type":"text","text":"Hello!"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":2}}"#;
const MESSAGE_EVENTS: &str = concat!(
    "event: message_start\n",
    r#"data: {"type":"message_start","message":{"id":"msg_first","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4-20250514","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":0}}}"#,
    "\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);
const RESPONSE_CALL: &str =
    r#"{"model":"native","input":"hello","stream":true,"cache_key":"own-response"}"#;
const MESSAGE_CALL: &str = r#"{"model":"native","messages":[{"role":"user","content":"hello"}],"max_tokens":16,"stream":true,"cache_key":"own-message"}"#;
const ASK: &str =
    r#"{"model":"native","messages":[{"role":"user","content":"hello"}],"max_tokens":16}"#;

// Counting the writes distinguishes a single store from two replacements of the same key.
struct Observed {
    memory: SlotBackend,
    reads: AtomicUsize,
    writes: Mutex<Vec<String>>,
    stored: Notify,
}

#[async_trait]
impl CacheBackend for Observed {
    fn default_ttl(&self) -> i64 {
        self.memory.default_ttl()
    }

    async fn async_get_cache(&self, key: &str) -> CacheResult<Option<CacheValue>> {
        let _previous = self.reads.fetch_add(1, Ordering::SeqCst);
        self.memory.async_get_cache(key).await
    }

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> CacheResult<()> {
        self.memory.async_set_cache(key, value, ttl).await?;
        self.writes.lock().unwrap().push(key.to_owned());
        self.stored.notify_one();
        Ok(())
    }
}

struct Gateway {
    state: Arc<ServerState>,
    routes: Router,
    cache: Arc<Observed>,
    upstream: Arc<Mutex<Vec<RequestMap>>>,
    tasks: JoinSet<()>,
    base: String,
}

async fn gateway(model: &str, media: &'static str, answer: String) -> Gateway {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&upstream);
    let provider = Router::new().fallback(move |body: Bytes| async move {
        let request = serde_json::from_slice::<RequestMap>(&body).unwrap();
        record.lock().unwrap().push(request);
        ([(header::CONTENT_TYPE, media)], answer)
    });
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        serve(listener, provider).await.unwrap();
    });
    let state = installed(model, &base);
    let cache = observe(&state);
    let routes = router(Arc::clone(&state), Router::new(), Router::new());
    Gateway {
        state,
        routes,
        cache,
        upstream,
        tasks,
        base,
    }
}

fn observe(state: &ServerState) -> Arc<Observed> {
    let cache = Arc::new(Observed {
        memory: SlotBackend {
            cache: memory_cache(),
        },
        reads: AtomicUsize::new(0),
        writes: Mutex::default(),
        stored: Notify::new(),
    });
    let backend = Backend::Injected(Arc::<Observed>::clone(&cache));
    let mut held = cache_over(backend, LiteLlmCacheType::Local);
    Arc::get_mut(&mut held).unwrap().supported_call_types =
        vec![Supported::Responses, Supported::AnthropicMessages];
    *state.shared.response_cache.held.write().unwrap() = Some(LiveCache {
        cache: held,
        redis: RedisOverrides::default(),
    });
    cache
}

fn installed(model: &str, base: &str) -> Arc<ServerState> {
    let suffix = if model == OPENAI { "/v1" } else { "" };
    let lookup = BTreeMap::<String, String>::new();
    let config = ConfigLoader { lookup }.load(&format!(
        "model_list:\n  - model_name: native\n    litellm_params: {{model: {model}, api_base: '{base}{suffix}', api_key: oracle-key, timeout: 5}}\ngeneral_settings:\n  master_key: sk-test-master\n"
    ))
    .unwrap();
    let state = state_for(&config);
    let handle = &state.shared.router;
    let construction = RouterConstruction::default();
    let built = handle.install_from_config(&config, true, construction);
    assert!(built.unwrap());
    state
}

impl Gateway {
    async fn call(&self, path: &str, body: &str) -> (HeaderMap, String) {
        let request = Request::post(path)
            .header(header::AUTHORIZATION, "Bearer sk-test-master")
            .header(header::CONTENT_TYPE, JSON)
            .body(Body::from(body.to_owned()))
            .unwrap();
        let reply = self.routes.clone().oneshot(request).await.unwrap();
        let (parts, received) = reply.into_parts();
        let bytes = to_bytes(received, 65_536).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert_eq!(parts.status, StatusCode::OK, "{text}");
        (parts.headers, text)
    }

    async fn finish(mut self, calls: usize, reads: usize, writes: &[&str]) {
        drain_tasks(&self.state).await;
        self.state.shared.cache_writes.wait_idle().await;
        self.tasks.shutdown().await;
        assert_eq!(self.cache.reads.load(Ordering::SeqCst), reads);
        assert_eq!(self.cache.writes.lock().unwrap().as_slice(), writes);
        let sent = self.upstream.lock().unwrap();
        assert_eq!(sent.len(), calls);
        let controls = ["cache", "cache_key", "caching"];
        assert!(
            sent.iter()
                .flat_map(RequestMap::keys)
                .all(|key| !controls.contains(&key.as_str()))
        );
    }

    async fn replay(&self, path: &str, request: &str, key: &str) -> String {
        let (miss, first) = self.call(path, request).await;
        assert!(!miss.contains_key(KEY));
        assert!(!first.is_empty());
        timeout(Duration::from_secs(5), self.cache.stored.notified())
            .await
            .unwrap();
        let (hit, second) = self.call(path, request).await;
        assert_eq!(hit[KEY], key);
        assert!(hit[header::CONTENT_TYPE].to_str().unwrap().starts_with(SSE));
        second
    }
}

fn response_events() -> String {
    format!(
        "event: response.created\ndata: {{\"type\":\"response.created\",\"sequence_number\":0,\"response\":{RESPONSE}}}\n\nevent: response.completed\ndata: {{\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{RESPONSE}}}\n\n"
    )
}

#[tokio::test]
async fn responses_store_provider_id() {
    let server = gateway(OPENAI, SSE, response_events()).await;
    let replay = server
        .replay("/responses", RESPONSE_CALL, "own-response")
        .await;
    assert!(replay.contains("response.completed"), "{replay}");
    assert!(!replay.contains("resp_first"));
    let stored = server.cache.memory.get_cache("own-response").unwrap();
    let Some(CacheValue::Object(envelope)) = stored else {
        panic!("missing response envelope");
    };
    let Some(CacheValue::Text(payload)) = envelope.get(RESPONSE_FIELD) else {
        panic!("missing response payload");
    };
    let response: ResponsesApiResponse = serde_json::from_str(payload).unwrap();
    assert_eq!(decode_previous_response_id(&response.id), "resp_first");
    server.finish(1, 2, &["own-response"]).await;
}

#[rstest]
#[case::empty(None)]
#[case::shared_key(Some(chat_dict("cached chat")))]
#[tokio::test]
async fn responses_bridge_skips_store(#[case] existing: Option<CacheValue>) {
    // Only Responses and Messages are cacheable here. A chat stream has no outer Responses write.
    let chunks = concat!(
        r#"data: {"id":"chat_a","object":"chat.completion.chunk","created":1741476542,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"role":"assistant","content":"bridged"},"finish_reason":null}]}"#,
        "\n\n",
        r#"data: {"id":"chat_a","object":"chat.completion.chunk","created":1741476542,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#,
        "\n\ndata: [DONE]\n\n",
    );
    let server = gateway(OPENAI, SSE, chunks.to_owned()).await;
    if let Some(chat) = &existing {
        server
            .cache
            .memory
            .set_cache("bridged", chat.clone(), None)
            .unwrap();
    }
    let request = r#"{"model":"native","input":"hello","use_chat_completions_api":true,"stream":true,"cache_key":"bridged","caching":true}"#;
    for _ in 0_u8..2 {
        let (headers, body) = server.call("/v1/responses", request).await;
        assert!(!headers.contains_key(KEY));
        assert!(body.contains("response.completed"), "{body}");
        assert!(body.contains("bridged"), "{body}");
        server.state.shared.cache_writes.wait_idle().await;
        assert_eq!(server.cache.memory.get_cache("bridged").unwrap(), existing);
    }
    server.finish(2, 2, &[]).await;
}

#[tokio::test]
async fn messages_one_stream_write() {
    let server = gateway(ANTHROPIC, SSE, MESSAGE_EVENTS.to_owned()).await;
    let replay = server
        .replay("/v1/messages", MESSAGE_CALL, "own-message")
        .await;
    assert!(replay.contains("event: message_start"), "{replay}");
    assert!(replay.contains("event: message_stop"), "{replay}");
    server.finish(1, 2, &["own-message"]).await;
}

#[tokio::test]
async fn responses_no_store_stream() {
    let server = gateway(OPENAI, SSE, response_events()).await;
    let request = r#"{"model":"native","input":"hello","stream":true,"cache":{"no-store":true}}"#;
    let (_, body) = server.call("/v1/responses", request).await;
    assert!(body.contains("response.completed"), "{body}");
    server.finish(1, 1, &[]).await;
}

#[rstest]
#[case::json(JSON, MESSAGE, "false", "msg_first")]
#[case::stream(SSE, MESSAGE_EVENTS, "true", "message_stop")]
#[tokio::test]
async fn messages_no_store(
    #[case] media: &'static str,
    #[case] answer: &str,
    #[case] stream: &str,
    #[case] expected: &str,
) {
    let server = gateway(ANTHROPIC, media, answer.to_owned()).await;
    let request = format!(
        r#"{{"model":"native","messages":[{{"role":"user","content":"hello"}}],"max_tokens":16,"stream":{stream},"cache":{{"no-store":true}}}}"#
    );
    let (_, body) = server.call("/v1/messages", &request).await;
    assert!(body.contains(expected), "{body}");
    server.finish(1, 1, &[]).await;
}

#[rstest]
#[case::no_cache(r#""cache":{"no-cache":true}"#)]
#[case::disabled(r#""caching":false"#)]
#[tokio::test]
async fn responses_bypass_lookup(#[case] control: &str) {
    let server = gateway(OPENAI, JSON, RESPONSE.to_owned()).await;
    let request =
        format!(r#"{{"model":"native","input":"hello","cache_key":"refresh",{control}}}"#);
    let (headers, _) = server.call("/v1/responses", &request).await;
    assert!(!headers.contains_key(KEY));
    server.finish(1, 0, &["refresh"]).await;
}

// Swap only the deployment behind one group, so the test doesn't depend on a random shuffle.
#[tokio::test]
async fn messages_deployment_keys() {
    let mut server = gateway(ANTHROPIC, JSON, MESSAGE.to_owned()).await;
    let _first = server.call("/v1/messages", ASK).await;
    server.state.shared.cache_writes.wait_idle().await;
    let other = installed("anthropic/claude-3-haiku-20240307", &server.base);
    *other.shared.response_cache.held.write().unwrap() = server.state.shared.response_cache.live();
    drain_tasks(&server.state).await;
    server.routes = router(Arc::clone(&other), Router::new(), Router::new());
    server.state = other;
    let _second = server.call("/v1/messages", ASK).await;
    server.state.shared.cache_writes.wait_idle().await;
    let keys = server.cache.writes.lock().unwrap().clone();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1]);
    server.finish(2, 2, &[&keys[0], &keys[1]]).await;
}
