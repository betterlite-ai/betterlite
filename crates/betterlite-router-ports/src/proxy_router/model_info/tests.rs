#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup as _};
use betterlite_models::source::CatalogStore;
use serde_json::Number;
use serde_json::value::RawValue;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use super::tables::fireworks_catalog;
use super::{LiveSources, RouterModelInfo, RouterModelInfoLookup as _, SelfHostedLookups};
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;

const MAP: &str = r#"{
  "fireworks_ai/accounts/fireworks/models/some-model": {"litellm_provider": "fireworks_ai"},
  "some-model": {"litellm_provider": "fireworks_ai"},
  "other-model": {"litellm_provider": "openai"}
}"#;

const OLLAMA_CONFIG: &str = "
model_list:
  - model_name: runtime
    litellm_params: {model: ollama/test-runtime}
    model_info: {id: runtime-ollama}
";

const OLLAMA_CHAT_CONFIG: &str = "
model_list:
  - model_name: runtime
    litellm_params: {model: ollama_chat/test-runtime}
    model_info: {id: runtime-ollama-chat}
";

const LEMONADE_CONFIG: &str = "
model_list:
  - model_name: citrus
    litellm_params: {model: lemonade/team/test-runtime, api_key: lemonade}
    model_info: {id: runtime-lemonade}
";

const OLLAMA_TWO_CONFIG: &str = "
model_list:
  - model_name: runtime-one
    litellm_params: {model: ollama/test-runtime}
    model_info: {id: runtime-one}
  - model_name: runtime-two
    litellm_params: {model: ollama/test-runtime}
    model_info: {id: runtime-two}
";

const OLLAMA_REPLY: &str = r#"{"model_info":{"llama.context_length":8192},"template":"{{ if .Tools }}Use the supplied functions.{{ end }}"}"#;

fn cost_map() -> ModelCostMap {
    ModelCostMap::parse(MAP.as_bytes()).expect("the fixture cost map parses")
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn number(value: u64) -> Json {
    Json::Number(Number::from(value))
}

fn loaded(source: &str, environment: &[(&str, &str)]) -> Config {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .expect("the config loads")
}

fn live_router(config: &Config) -> ProxyRouter {
    let parts = RouterParts::from_config(config, false, RouterConstruction::default());
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the proxy policy resolves");
    let lookups = SelfHostedLookups {
        client: ProxiedClient::outbound(&Arc::new(policy)).expect("the outbound client builds"),
        credentials: SelfHostedCredentials::from_config(config),
    };
    let live = LiveSources {
        model_cost: Arc::new(CatalogStore::bundled()),
        lookups,
    };
    ProxyRouter::build_live(parts, live).expect("the live router builds")
}

fn registered_entry(router: &ProxyRouter, key: &str) -> JsonObject {
    let registered = router.cost_map_snapshot();
    let raw = registered
        .entries
        .get(key)
        .expect("the registered cost entry");
    match serde_json::from_str::<Json>(raw.get()).expect("the registered entry parses") {
        Json::Object(fields) => fields,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            panic!("the registered entry is an object")
        }
    }
}

struct LiveServer {
    base: String,
    recorded: Arc<Mutex<Vec<String>>>,
    _tasks: JoinSet<()>,
}

impl LiveServer {
    async fn start(replies: Vec<Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the test server binds");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("the test server address")
        );
        let recorded: Arc<Mutex<Vec<String>>> = Arc::default();
        let mut tasks = JoinSet::new();
        tasks.spawn(accept_loop(
            listener,
            Arc::clone(&recorded),
            Arc::from(replies),
        ));
        Self {
            base,
            recorded,
            _tasks: tasks,
        }
    }

    fn requests(&self) -> Vec<String> {
        self.recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

async fn accept_loop(
    listener: TcpListener,
    recorded: Arc<Mutex<Vec<String>>>,
    replies: Arc<[Vec<u8>]>,
) {
    let mut connections = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        let connection_recorded = Arc::clone(&recorded);
        let connection_replies = Arc::clone(&replies);
        connections.spawn(serve_connection(
            stream,
            connection_recorded,
            connection_replies,
        ));
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    recorded: Arc<Mutex<Vec<String>>>,
    replies: Arc<[Vec<u8>]>,
) {
    let mut buffer = Vec::new();
    let Some(request) = read_request(&mut stream, &mut buffer).await else {
        return;
    };
    let position = {
        let mut requests = recorded.lock().unwrap_or_else(PoisonError::into_inner);
        let position = requests.len();
        requests.push(request);
        position
    };
    let Some(reply) = replies.get(position).or_else(|| replies.last()) else {
        return;
    };
    let _written = stream.write_all(reply).await;
}

fn header_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|start| start.saturating_add(4))
}

async fn read_more(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> bool {
    let mut chunk = [0_u8; 4096];
    let read = stream.read(&mut chunk).await.unwrap_or(0);
    buffer.extend_from_slice(chunk.get(..read).unwrap_or_default());
    read > 0
}

async fn read_request(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> Option<String> {
    let end = loop {
        if let Some(end) = header_end(buffer) {
            break end;
        }
        if !read_more(stream, buffer).await {
            return None;
        }
    };
    let head = String::from_utf8(buffer.get(..end)?.to_vec()).ok()?;
    let length: usize = head
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
        .unwrap_or(0);
    let total = end.saturating_add(length);
    while buffer.len() < total {
        if !read_more(stream, buffer).await {
            return None;
        }
    }
    String::from_utf8(buffer.get(..total)?.to_vec()).ok()
}

fn json_reply(status: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn seed_probe(router: &ProxyRouter) {
    let probe = RawValue::from_string(r#"{"key":"probe"}"#.to_owned()).expect("probe parses");
    let snapshot = router.live_snapshot();
    snapshot
        .model_info_cache
        .remember("probe-model", None, &probe);
    snapshot
        .metadata_caches
        .full
        .remember("probe-model", None, &probe);
    snapshot
        .metadata_caches
        .helper
        .remember("probe-model", None, &probe);
}

fn cache_sizes(router: &ProxyRouter) -> (usize, usize, usize) {
    let snapshot = router.live_snapshot();
    (
        snapshot.model_info_cache.cache_info().currsize,
        snapshot.metadata_caches.full.cache_info().currsize,
        snapshot.metadata_caches.helper.cache_info().currsize,
    )
}

fn clear_as_registration(router: &ProxyRouter) {
    let current = router.lookup.model_cost.load();
    let resolution = router.lookup.resolution(&current);
    let snapshot = router.live_snapshot();
    let lookup = RouterModelInfo {
        cost_map: &router.cost_map_snapshot(),
        resolution: &resolution,
        hf: &router.hf,
        snapshot: &snapshot,
        metadata: &router.metadata,
    };
    lookup.clear_caches();
}

#[test]
fn the_fireworks_catalog_holds_the_prefixed_entries_and_the_models_own_key() {
    let catalog = fireworks_catalog(&cost_map(), Some("fireworks_ai"), "some-model");
    assert!(catalog.contains_key("fireworks_ai/accounts/fireworks/models/some-model"));
    assert!(catalog.contains_key("some-model"));
    assert!(!catalog.contains_key("other-model"));
}

#[test]
fn a_catalog_for_another_provider_stays_empty() {
    let map = cost_map();
    assert!(fireworks_catalog(&map, Some("openai"), "some-model").is_empty());
    assert!(fireworks_catalog(&map, None, "some-model").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_build_registers_ollama_runtime_context_length() {
    let server = LiveServer::start(vec![json_reply("200 OK", OLLAMA_REPLY)]).await;
    let config = loaded(OLLAMA_CONFIG, &[("OLLAMA_API_BASE", server.base.as_str())]);
    let router = live_router(&config);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("POST /api/show HTTP/1.1\r\n"));
    assert!(requests[0].ends_with(r#"{"name":"test-runtime"}"#));
    let fields = registered_entry(&router, "test-runtime");
    assert_eq!(fields.get("key"), Some(&text("test-runtime")));
    assert_eq!(fields.get("max_tokens"), Some(&number(8192)));
    assert_eq!(fields.get("max_input_tokens"), Some(&number(8192)));
    assert_eq!(fields.get("max_output_tokens"), Some(&number(8192)));
    assert_eq!(
        fields.get("supports_function_calling"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        fields.get("supported_openai_params"),
        Some(&Json::List(
            [
                "max_tokens",
                "stream",
                "top_p",
                "temperature",
                "seed",
                "frequency_penalty",
                "stop",
                "response_format",
                "max_completion_tokens",
                "reasoning_effort",
            ]
            .into_iter()
            .map(text)
            .collect()
        ))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_ollama_chat_params() {
    let server = LiveServer::start(vec![json_reply("200 OK", OLLAMA_REPLY)]).await;
    let config = loaded(
        OLLAMA_CHAT_CONFIG,
        &[("OLLAMA_API_BASE", server.base.as_str())],
    );
    let router = live_router(&config);
    assert_eq!(server.requests().len(), 1);

    let expected = Json::List(
        [
            "max_tokens",
            "max_completion_tokens",
            "stream",
            "top_p",
            "temperature",
            "seed",
            "frequency_penalty",
            "stop",
            "tools",
            "tool_choice",
            "functions",
            "response_format",
            "reasoning_effort",
        ]
        .into_iter()
        .map(text)
        .collect(),
    );
    let registered = registered_entry(&router, "test-runtime");
    assert_eq!(registered.get("supported_openai_params"), Some(&expected));
    assert!(
        router
            .model_info("ollama_chat/test-runtime", None)
            .is_none()
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_registration_knows_an_earlier_registered_key() {
    let server = LiveServer::start(vec![json_reply("200 OK", OLLAMA_REPLY)]).await;
    let config = loaded(
        OLLAMA_TWO_CONFIG,
        &[("OLLAMA_API_BASE", server.base.as_str())],
    );
    let router = live_router(&config);
    assert_eq!(server.requests().len(), 1);
    let fields = registered_entry(&router, "test-runtime");
    assert_eq!(fields.get("key"), Some(&text("test-runtime")));
    assert_eq!(fields.get("max_input_tokens"), Some(&number(8192)));
    assert!(
        !router
            .cost_map_snapshot()
            .entries
            .contains_key("ollama/test-runtime")
    );
    let info = router
        .model_info("ollama/test-runtime", None)
        .expect("registered model info");
    assert_eq!(info.get("max_input_tokens"), Some(&number(8192)));
    assert_eq!(info.get("key"), Some(&text("test-runtime")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_ollama_read_uses_registered_metadata_without_asking() {
    let server = LiveServer::start(vec![json_reply("200 OK", OLLAMA_REPLY)]).await;
    let config = loaded(OLLAMA_CONFIG, &[("OLLAMA_API_BASE", server.base.as_str())]);
    let router = live_router(&config);
    assert_eq!(server.requests().len(), 1);
    let fields = registered_entry(&router, "test-runtime");
    let info = router
        .model_info("ollama/test-runtime", None)
        .expect("registered model info");
    assert_eq!(info.get("max_tokens"), Some(&number(8192)));
    assert_eq!(info.get("max_input_tokens"), Some(&number(8192)));
    assert_eq!(info.get("max_output_tokens"), Some(&number(8192)));
    assert_eq!(
        info.get("supports_function_calling"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        info.get("supported_openai_params"),
        fields.get("supported_openai_params")
    );
    let cached = router
        .model_info("ollama/test-runtime", None)
        .expect("cached model info");
    assert_eq!(cached, info);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_lemonade_reads_ask_the_server_once() {
    let first =
        r#"{"recipe_options":{"ctx_size":2048},"max_input_tokens":1024,"max_output_tokens":256}"#;
    let second =
        r#"{"recipe_options":{"ctx_size":8192},"max_input_tokens":4096,"max_output_tokens":512}"#;
    let server = LiveServer::start(vec![
        json_reply("200 OK", first),
        json_reply("200 OK", second),
    ])
    .await;
    let api_base = format!("{}/api/v1", server.base);
    let config = loaded(LEMONADE_CONFIG, &[("LEMONADE_API_BASE", api_base.as_str())]);
    let router = live_router(&config);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with("GET /api/v1/models/team%2Ftest-runtime HTTP/1.1\r\n"));
    let fields = registered_entry(&router, "lemonade/team/test-runtime");
    assert_eq!(fields.get("max_input_tokens"), Some(&number(2048)));
    assert_eq!(fields.get("max_output_tokens"), Some(&number(256)));
    assert_eq!(fields.get("max_tokens"), Some(&number(256)));
    let info = router
        .model_info("lemonade/team/test-runtime", None)
        .expect("live model info");
    assert_eq!(info.get("max_input_tokens"), Some(&number(8192)));
    assert_eq!(info.get("max_output_tokens"), Some(&number(512)));
    assert_eq!(info.get("max_tokens"), Some(&number(512)));
    let cached = router
        .model_info("lemonade/team/test-runtime", None)
        .expect("cached model info");
    assert_eq!(cached, info);
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_clearing_caches_makes_the_next_read_ask_again() {
    let replies = vec![
        json_reply("200 OK", r#"{"recipe_options":{"ctx_size":2048}}"#),
        json_reply("200 OK", r#"{"recipe_options":{"ctx_size":8192}}"#),
        json_reply(
            "200 OK",
            r#"{"recipe_options":{"ctx_size":4096},"max_output_tokens":64}"#,
        ),
    ];
    let server = LiveServer::start(replies).await;
    let api_base = format!("{}/api/v1", server.base);
    let config = loaded(LEMONADE_CONFIG, &[("LEMONADE_API_BASE", api_base.as_str())]);
    let router = live_router(&config);
    let info = router
        .model_info("lemonade/team/test-runtime", None)
        .expect("live model info");
    assert_eq!(info.get("max_input_tokens"), Some(&number(8192)));
    seed_probe(&router);
    let (model_info_size, full_size, helper_size) = cache_sizes(&router);
    assert!(model_info_size > 0 && full_size > 0 && helper_size > 0);
    clear_as_registration(&router);
    assert_eq!(cache_sizes(&router), (0, 0, 0));
    let again = router
        .model_info("lemonade/team/test-runtime", None)
        .expect("fresh model info");
    assert_eq!(again.get("max_input_tokens"), Some(&number(4096)));
    assert_eq!(again.get("max_output_tokens"), Some(&number(64)));
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_build_without_live_lookups_asks_nothing() {
    let server = LiveServer::start(vec![json_reply("200 OK", OLLAMA_REPLY)]).await;
    let config = loaded(OLLAMA_CONFIG, &[("OLLAMA_API_BASE", server.base.as_str())]);
    let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let router = ProxyRouter::build(parts).expect("the router builds");
    assert!(server.requests().is_empty());
    drop(router.model_info("ollama/test-runtime", None));
    assert!(server.requests().is_empty());
}
