#![cfg(test)]

use std::collections::BTreeMap;
use std::iter::repeat_with;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use betterlite_auth::auth_model_lists::complete_list::{ListingFlags, ListingRequest};
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels as _;
use betterlite_auth::auth_model_lists::wildcard::WildcardError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::available_models::cache::{AvailableModelsCache, CACHE_CAPACITY};
use betterlite_models::available_models::parameters::LiteLlmParams;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_listing::available::AvailableModelsRequest;
use futures_util::FutureExt as _;
use futures_util::future::try_join_all;
use futures_util::poll;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Builder;
use tokio::sync::oneshot;
use tokio::task::{JoinSet, yield_now};
use tokio::time::{advance, timeout};

use super::Slot;
use super::deployments::{RouterListing, available_parameters};
use crate::app::inference::router_completion::tests::install_router;
use crate::health_readiness::tests::support::capture_logs;
use crate::model_list::Grants;
use crate::model_list::discovery::{Execution, Listing};
use crate::routes::tests::{snapshot_over, state_for};
use crate::server::shared_state::shared;
use crate::state::ServerState;

const CATALOG: &str = r#"{"ollama/llama3": {"litellm_provider": "ollama"}}"#;
const TAGS: &str =
    r#"{"models":[{"name":"qwen"},{"name":"llama3"},{"name":"llama3"},{"name":"ollama/qwen"}]}"#;
const ONE_TAG: &str = r#"{"models":[{"name":"llama3"}]}"#;
const LEMONADE_MODELS: &str = r#"{"data":[{"id":"test-model"}]}"#;
const LEMONADE_OK: Reply = Reply {
    status: 200,
    body: LEMONADE_MODELS,
};
const ALL_TAGS: Reply = Reply {
    status: 200,
    body: TAGS,
};
const SINGLE_TAG: Reply = Reply {
    status: 200,
    body: ONE_TAG,
};
const CHECKED: &str = "litellm_settings:\n  check_provider_endpoint: true\n";
const OPENAI_KEY_SOURCE: &str = "litellm_settings:\n  check_provider_endpoint: true\n  openai_key: sk-openai\nmodel_list:\n  - model_name: 'ollama/*'\n    litellm_params: {model: ollama/llama3}\n";

#[derive(Clone, Copy)]
struct Reply {
    status: u16,
    body: &'static str,
}

// The listing call a scenario runs once its mock server is listening.
enum Call<'listing> {
    Authorized(&'listing IndexMap<String, Vec<String>>),
    Valid(Option<&'listing str>, &'listing ModelParameters),
}

// The config the wildcard cases boot: one proxy model whose provider segment the listing expands.
fn wildcard_source(proxy_model: &str, deployment_model: &str) -> String {
    format!(
        "{CHECKED}model_list:\n  - model_name: '{proxy_model}'\n    litellm_params: {{model: {deployment_model}}}\n"
    )
}

fn slot(source: &str, environment: &BTreeMap<String, String>, catalog: &str) -> Slot {
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .expect("the config");
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the client");
    let model_cost = Arc::new(CatalogStore::from(snapshot_over(catalog)));
    let shared = shared(model_cost, client, environment.clone()).expect("the shared state");
    Slot::new(&config, &shared)
}

fn env_map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn litellm_parameters(api_base: &str, api_key: Option<&str>) -> ModelParameters {
    let mut fields = JsonObject::new();
    fields.insert(
        String::from("model"),
        Json::Text(String::from("ollama/llama3")),
    );
    fields.insert(String::from("api_base"), Json::Text(api_base.to_owned()));
    if let Some(key) = api_key {
        fields.insert(String::from("api_key"), Json::Text(key.to_owned()));
    }
    ModelParameters::parse(&fields).expect("the parameters")
}

fn request(groups: &IndexMap<String, Vec<String>>) -> ListingRequest<'_> {
    ListingRequest {
        key_models: &[],
        team_models: &[],
        user_model: None,
        team_id: None,
        model_access_groups: groups,
        flags: ListingFlags::default(),
    }
}

async fn loopback() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    (listener, base)
}

// The one loopback reply the listing's GET reaches, with the request head it read back.
async fn serve_once(listener: &TcpListener, reply: Reply) -> String {
    let Ok(Ok((socket, _))) = timeout(Duration::from_secs(5), listener.accept()).await else {
        return String::new();
    };
    respond(socket, reply).await
}

async fn respond(mut socket: TcpStream, reply: Reply) -> String {
    let mut received = Vec::new();
    while !received.ends_with(b"\r\n\r\n") {
        let Ok(byte) = socket.read_u8().await else {
            return String::from_utf8(received).unwrap_or_default();
        };
        received.push(byte);
    }
    let head = format!(
        "HTTP/1.1 {} Reason\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        reply.status,
        reply.body.len(),
        reply.body
    );
    let _written = socket.write_all(head.as_bytes()).await;
    String::from_utf8(received).unwrap_or_default()
}

// The listing call blocks inside block_in_place, so the mock server runs as its own task.
async fn listed(
    listener: TcpListener,
    reply: Reply,
    slot: &Slot,
    call: Call<'_>,
) -> (Vec<String>, String) {
    let mut server = JoinSet::new();
    server.spawn(async move { serve_once(&listener, reply).await });
    let models = match call {
        Call::Authorized(groups) => slot
            .authorized_models(&request(groups))
            .expect("the listing"),
        Call::Valid(provider, parameters) => {
            let listing = Listing::from(&slot.providers);
            let names = listing.valid_models(provider, Some(parameters)).unwrap();
            assert!(names.is_empty());
            assert!(listing.resolve(Execution::Worker).await.unwrap());
            listing.valid_models(provider, Some(parameters)).unwrap()
        }
    };
    let wire = server
        .join_next()
        .await
        .expect("the mock task")
        .expect("the mock server");
    (models, wire)
}

fn installed(source: &str, lookup: BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader { lookup }.load(source).unwrap();
    let state = state_for(&config);
    assert!(install_router(&state, false));
    state
}

fn ollama_rows(base: &str, private_path: &str) -> String {
    format!(
        "{CHECKED}model_list:
  - model_name: ollama/*
    litellm_params: {{model: ollama/*, api_base: '{base}'}}
    model_info: {{id: '*'}}
  - model_name: ollama/*
    litellm_params: {{model: ollama/*, api_base: '{base}{private_path}', api_key: sk-explicit}}
    model_info: {{id: private-tags}}
"
    )
}

async fn serve_pair(
    listener: TcpListener,
    first: Reply,
    second: Reply,
) -> (String, String, TcpListener) {
    let first_request = serve_once(&listener, first).await;
    let second_request = serve_once(&listener, second).await;
    (first_request, second_request, listener)
}

fn authorization(wire: &str) -> Vec<&str> {
    wire.lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.trim())
        .collect()
}

#[rstest]
#[case::distinct_bases("/private")]
#[case::same_base_distinct_keys("")]
#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_cache_tags(#[case] private_path: &str) {
    let (listener, base) = loopback().await;
    let environment = env_map(&[("OLLAMA_API_KEY", "sk-ambient"), ("OLLAMA_API_BASE", &base)]);
    let state = installed(&ollama_rows(&base, private_path), environment);
    let mut server = JoinSet::new();
    let second = Reply {
        status: 200,
        body: r#"{"models":[{"name":"llama3"},{"name":"falcon"}]}"#,
    };
    server.spawn(serve_pair(listener, ALL_TAGS, second));
    let groups = IndexMap::new();
    let listing = request(&groups);
    let slot = &state.auth_model_lists;
    let names = slot.authorized_models(&listing).unwrap();
    let expected = [
        "ollama/llama3",
        "ollama/qwen",
        "ollama/falcon",
        "ollama/llama3",
    ];
    assert_eq!(names, expected);
    let (public, private, pending) = server.join_next().await.unwrap().unwrap();
    assert!(public.starts_with("GET /api/tags "));
    assert!(authorization(&public).is_empty());
    assert!(private.starts_with(&format!("GET {private_path}/api/tags ")));
    assert_eq!(authorization(&private), ["Bearer sk-explicit"]);
    assert_eq!(slot.authorized_models(&listing).unwrap(), names);
    timeout(Duration::from_millis(100), pending.accept())
        .await
        .unwrap_err();
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_key_digest() {
    let (listener, base) = loopback().await;
    let slot = slot(CHECKED, &BTreeMap::new(), CATALOG);
    let params = litellm_parameters(&base, Some("sk-deployment"));
    let call = Call::Valid(Some("ollama"), &params);
    let (names, wire) = listed(listener, SINGLE_TAG, &slot, call).await;
    assert_eq!(names, ["ollama/llama3"]);
    assert_eq!(authorization(&wire), ["Bearer sk-deployment"]);
    let mut identity = available_parameters(&params);
    identity.api_key = Some(SecretString::from(hash_token("sk-deployment")));
    assert_eq!(
        slot.providers
            .lookup(ProviderId::Ollama, &identity)
            .unwrap(),
        Some(names)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_cache_rpm() {
    let (listener, base) = loopback().await;
    let source = format!(
        "{CHECKED}model_list:
  - model_name: ollama/*
    litellm_params: {{model: ollama/*, api_base: '{base}', api_key: sk-same, rpm: 10}}
    model_info: {{id: '*'}}
  - model_name: ollama/*
    litellm_params: {{model: ollama/*, api_base: '{base}', api_key: sk-same, rpm: 20}}
    model_info: {{id: second}}
"
    );
    let state = installed(&source, BTreeMap::new());
    let mut server = JoinSet::new();
    server.spawn(serve_pair(listener, SINGLE_TAG, ALL_TAGS));
    let names = granted(&state, &["ollama/*"]).await;
    assert_eq!(names, ["ollama/llama3", "ollama/llama3", "ollama/qwen"]);
    let (low, high, pending) = server.join_next().await.unwrap().unwrap();
    assert!(low.starts_with("GET /api/tags "));
    assert!(high.starts_with("GET /api/tags "));
    assert_eq!(authorization(&low), ["Bearer sk-same"]);
    assert_eq!(authorization(&high), ["Bearer sk-same"]);
    assert_eq!(granted(&state, &["ollama/*"]).await, names);
    timeout(Duration::from_millis(100), pending.accept())
        .await
        .unwrap_err();
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_equal_params() {
    let (listener, base) = loopback().await;
    let source = format!(
        "{CHECKED}model_list:
  - model_name: ollama/*
    litellm_params: {{model: ollama/*, api_base: '{base}', rpm: 20}}
    model_info: {{id: '*'}}
  - model_name: ollama/*
    litellm_params: {{rpm: 20, api_base: '{base}', model: ollama/*}}
    model_info: {{id: second}}
"
    );
    let state = installed(&source, BTreeMap::new());
    let groups = IndexMap::new();
    let call = Call::Authorized(&groups);
    let (names, wire) = listed(listener, ALL_TAGS, &state.auth_model_lists, call).await;
    assert!(wire.starts_with("GET /api/tags "));
    assert_eq!(
        names,
        [
            "ollama/llama3",
            "ollama/qwen",
            "ollama/llama3",
            "ollama/qwen"
        ]
    );
}

async fn granted(state: &Arc<ServerState>, models: &[&str]) -> Vec<String> {
    let fields = format!(r#"{{"models":{}}}"#, serde_json::to_string(models).unwrap());
    let auth =
        UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(&fields).unwrap())).unwrap();
    let router = RouterListing::current(&state.shared.router).unwrap();
    let grants = Grants {
        state,
        auth: &auth,
        router: Some(&router),
        expanded: false,
        request: AvailableModelsRequest::default(),
    };
    grants.names().await.unwrap()
}

fn default_rows(base: String) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&wildcard_source("ollama/*", "ollama/*"))
    .unwrap();
    let state = state_for(&config);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let mut first = parts.entries.pop().unwrap();
    first
        .litellm_params
        .insert("api_base".to_owned(), Json::Text(base));
    first
        .litellm_params
        .insert("use_litellm_proxy".to_owned(), Json::Null);
    first
        .model_info
        .insert("id".to_owned(), Json::Text("*".to_owned()));
    let mut second = first.clone();
    second
        .litellm_params
        .insert("use_litellm_proxy".to_owned(), Json::Bool(false));
    second
        .model_info
        .insert("id".to_owned(), Json::Text("other".to_owned()));
    parts.entries.extend([first, second]);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_false_default() {
    let (listener, base) = loopback().await;
    let state = default_rows(base);
    let live = RouterListing::current(&state.shared.router).unwrap();
    let rows = &live.snapshot.models;
    assert!(!rows[0].litellm_params.contains_key("use_litellm_proxy"));
    assert_eq!(
        rows[1].litellm_params["use_litellm_proxy"],
        Json::Bool(false)
    );
    let mut server = JoinSet::new();
    server.spawn(async move {
        let wire = serve_once(&listener, ALL_TAGS).await;
        (wire, listener)
    });
    let names = granted(&state, &["ollama/*"]).await;
    assert_eq!(
        names,
        [
            "ollama/llama3",
            "ollama/qwen",
            "ollama/llama3",
            "ollama/qwen"
        ]
    );
    let (wire, pending) = server.join_next().await.unwrap().unwrap();
    assert!(wire.starts_with("GET /api/tags "));
    assert_eq!(granted(&state, &["ollama/*"]).await, names);
    timeout(Duration::from_millis(100), pending.accept())
        .await
        .unwrap_err();
}

fn start_listing(tasks: &mut JoinSet<Vec<String>>, state: &Arc<ServerState>, model: &'static str) {
    let shared = Arc::clone(state);
    tasks.spawn(async move { granted(&shared, &[model]).await });
}

async fn add_waiters(tasks: &mut JoinSet<Vec<String>>, state: &Arc<ServerState>, count: usize) {
    let waiters = repeat_with(|| {
        let shared = Arc::clone(state);
        let (started, ready) = oneshot::channel();
        tasks.spawn(async move {
            let mut call = Box::pin(granted(&shared, &["lemonade/*"]));
            assert!(poll!(&mut call).is_pending());
            started.send(()).unwrap();
            call.await
        });
        ready
    })
    .take(count);
    timeout(Duration::from_secs(2), try_join_all(waiters))
        .await
        .unwrap()
        .unwrap();
}

fn paired_state(fast: &str, slow: &str) -> Arc<ServerState> {
    let source = format!(
        "{CHECKED}model_list:
  - model_name: ollama/*
    litellm_params: {{model: ollama/*, api_base: '{fast}'}}
    model_info: {{id: '*'}}
  - model_name: lemonade/*
    litellm_params: {{model: lemonade/*, api_base: '{slow}'}}
    model_info: {{id: slow}}
"
    );
    installed(&source, BTreeMap::new())
}

async fn warm_and_hold(
    state: &Arc<ServerState>,
    fast: TcpListener,
    slow: &TcpListener,
    tasks: &mut JoinSet<Vec<String>>,
) -> TcpStream {
    let mut server = JoinSet::new();
    server.spawn(async move { serve_once(&fast, ALL_TAGS).await });
    assert_eq!(
        granted(state, &["ollama/*"]).await,
        ["ollama/llama3", "ollama/qwen"]
    );
    assert!(
        server
            .join_next()
            .await
            .unwrap()
            .unwrap()
            .starts_with("GET /api/tags ")
    );
    start_listing(tasks, state, "lemonade/*");
    let (socket, _) = timeout(Duration::from_secs(5), slow.accept())
        .await
        .unwrap()
        .unwrap();
    socket
}

async fn release_listing(
    socket: TcpStream,
    listener: TcpListener,
    mut tasks: JoinSet<Vec<String>>,
) {
    let duplicate = timeout(Duration::from_millis(100), listener.accept()).await;
    drop(listener);
    assert!(
        respond(socket, LEMONADE_OK)
            .await
            .starts_with("GET /models ")
    );
    duplicate.unwrap_err();
    while let Some(answer) = tasks.join_next().await {
        assert_eq!(answer.unwrap(), ["lemonade/test-model"]);
    }
}

#[test]
fn deployment_rows_concurrent() {
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (fast, base) = loopback().await;
        let (slow, url) = loopback().await;
        let state = paired_state(&base, &url);
        let mut misses = JoinSet::new();
        let socket = warm_and_hold(&state, fast, &slow, &mut misses).await;
        add_waiters(&mut misses, &state, 8).await;
        let mut hits = JoinSet::new();
        start_listing(&mut hits, &state, "ollama/*");
        let hit = timeout(Duration::from_secs(2), hits.join_next()).await;
        let mut spare = JoinSet::new();
        spare.spawn_blocking(|| ());
        let progress = timeout(Duration::from_secs(2), spare.join_next()).await;
        release_listing(socket, slow, misses).await;
        progress.unwrap().unwrap().unwrap();
        assert_eq!(
            hit.unwrap().unwrap().unwrap(),
            ["ollama/llama3", "ollama/qwen"]
        );
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_cancelled() {
    let (fast, base) = loopback().await;
    let (slow, url) = loopback().await;
    let state = paired_state(&base, &url);
    let tracker = state.shared.audit.tasks.lock().unwrap().clone();
    let mut calls = JoinSet::new();
    let socket = warm_and_hold(&state, fast, &slow, &mut calls).await;
    calls.shutdown().await;
    tracker.close();
    assert!(tracker.wait().now_or_never().is_none());
    assert!(
        respond(socket, LEMONADE_OK)
            .await
            .starts_with("GET /models ")
    );
    timeout(Duration::from_secs(2), tracker.wait())
        .await
        .unwrap();
    drop(slow);
    assert_eq!(
        granted(&state, &["lemonade/*"]).await,
        ["lemonade/test-model"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_late_expiry() {
    let (fast, base) = loopback().await;
    let (slow, url) = loopback().await;
    let state = paired_state(&base, &url);
    let seconds = Arc::new(AtomicU32::new(0));
    let clock = Arc::clone(&seconds);
    *state.auth_model_lists.providers.cache.lock().unwrap() =
        AvailableModelsCache::with_clock(Arc::new(move || {
            f64::from(clock.load(Ordering::Relaxed))
        }));
    let mut server = JoinSet::new();
    server.spawn(serve_pair(fast, SINGLE_TAG, ALL_TAGS));
    assert_eq!(granted(&state, &["ollama/*"]).await, ["ollama/llama3"]);
    let mut calls = JoinSet::new();
    let shared = Arc::clone(&state);
    calls.spawn(async move { granted(&shared, &["lemonade/*", "ollama/*"]).await });
    let (socket, _) = timeout(Duration::from_secs(2), slow.accept())
        .await
        .unwrap()
        .unwrap();
    seconds.store(1_001, Ordering::Relaxed);
    assert!(
        respond(socket, LEMONADE_OK)
            .await
            .starts_with("GET /models ")
    );
    let names = calls.join_next().await.unwrap().unwrap();
    assert_eq!(
        names,
        ["lemonade/test-model", "ollama/llama3", "ollama/qwen"]
    );
    let (_, refreshed, _) = server.join_next().await.unwrap().unwrap();
    assert!(refreshed.starts_with("GET /api/tags "));
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_retry_equal() {
    let (listener, base) = loopback().await;
    let source = format!(
        "{CHECKED}model_list:
  - model_name: lemonade/*
    litellm_params: {{model: lemonade/*, api_base: '{base}'}}
    model_info: {{id: first}}
  - model_name: lemonade/*
    litellm_params: {{model: lemonade/*, api_base: '{base}'}}
    model_info: {{id: second}}
"
    );
    let state = installed(&source, BTreeMap::new());
    let mut server = JoinSet::new();
    let failure = Reply {
        status: 500,
        body: "{}",
    };
    server.spawn(serve_pair(listener, failure, LEMONADE_OK));
    let names = granted(&state, &["lemonade/*"]).await;
    assert_eq!(names, ["lemonade/test-model"]);
    let (first, second, pending) = server.join_next().await.unwrap().unwrap();
    assert!(first.starts_with("GET /models "));
    assert!(second.starts_with("GET /models "));
    drop(pending);
    assert_eq!(
        granted(&state, &["lemonade/*"]).await,
        ["lemonade/test-model", "lemonade/test-model"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_wait_failure() {
    let (fast, base) = loopback().await;
    let (slow, url) = loopback().await;
    let state = paired_state(&base, &url);
    let mut misses = JoinSet::new();
    let socket = warm_and_hold(&state, fast, &slow, &mut misses).await;
    add_waiters(&mut misses, &state, 1).await;
    let failure = Reply {
        status: 500,
        body: "{}",
    };
    assert!(respond(socket, failure).await.starts_with("GET /models "));
    while let Some(answer) = timeout(Duration::from_secs(2), misses.join_next())
        .await
        .unwrap()
    {
        assert!(answer.unwrap().is_empty());
    }
    let mut server = JoinSet::new();
    server.spawn(async move { serve_once(&slow, LEMONADE_OK).await });
    assert_eq!(
        granted(&state, &["lemonade/*"]).await,
        ["lemonade/test-model"]
    );
    assert!(
        server
            .join_next()
            .await
            .unwrap()
            .unwrap()
            .starts_with("GET /models ")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_overflow() {
    let (fast, base) = loopback().await;
    let (slow, url) = loopback().await;
    let state = paired_state(&base, &url);
    let mut misses = JoinSet::new();
    let socket = warm_and_hold(&state, fast, &slow, &mut misses).await;
    // More distinct misses than both the result cache and the old operation registry could retain.
    let providers = &state.auth_model_lists.providers;
    let batch = Listing::from(providers);
    let scheduled = (0..1_001_usize)
        .filter_map(|index| {
            let params = litellm_parameters(&format!("{base}/{index}"), None);
            batch.valid_models(Some("openai"), Some(&params))
        })
        .count();
    assert_eq!(scheduled, 1_001);
    assert!(
        batch
            .resolve(Execution::Inline)
            .now_or_never()
            .unwrap()
            .unwrap()
    );
    assert_eq!(
        providers.cache.lock().unwrap().ttl_entries().len(),
        CACHE_CAPACITY
    );
    add_waiters(&mut misses, &state, 1).await;
    release_listing(socket, slow, misses).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_worker_limit() {
    let slot = slot(
        &wildcard_source("openai/*", "openai/*"),
        &BTreeMap::new(),
        CATALOG,
    );
    let providers = &slot.providers;
    let mut owners: Vec<_> = (0..16_usize)
        .map(|index| providers.flights.try_start(&index.to_string()).unwrap())
        .collect();
    let groups = IndexMap::new();
    assert!(matches!(
        slot.authorized_models(&request(&groups)),
        Err(WildcardError::Lookup)
    ));
    let pending = Listing::from(providers);
    assert_eq!(pending.valid_models(Some("openai"), None), Some(Vec::new()));
    let mut waiting = Box::pin(pending.resolve(Execution::Worker));
    assert!(poll!(&mut waiting).is_pending());
    drop(owners.pop());
    assert!(
        timeout(Duration::from_secs(2), waiting)
            .await
            .unwrap()
            .unwrap()
    );
    let cached = Listing::from(providers);
    assert_eq!(cached.valid_models(Some("openai"), None), Some(Vec::new()));
    assert!(!cached.resolve(Execution::Worker).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_inferred_star() {
    let (listener, base) = loopback().await;
    let environment = env_map(&[("LEMONADE_API_BASE", &base)]);
    let source = format!("{CHECKED}environment_variables: {{LEMONADE_API_KEY: sk-test}}\n");
    let slot = slot(&source, &environment, CATALOG);
    let mut server = JoinSet::new();
    server.spawn(async move {
        let reply = Reply {
            status: 200,
            body: r#"{"data":[{"id":"*"}]}"#,
        };
        serve_once(&listener, reply).await
    });
    let groups = IndexMap::new();
    let mut listing = request(&groups);
    listing.flags.infer_model_from_keys = true;
    assert_eq!(slot.authorized_models(&listing).unwrap(), ["lemonade/*"]);
    let wire = server.join_next().await.unwrap().unwrap();
    assert!(wire.starts_with("GET /models "));
    assert_eq!(slot.authorized_models(&listing).unwrap(), ["lemonade/*"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_inferred_hit() {
    let (listener, base) = loopback().await;
    let source = format!("{CHECKED}environment_variables: {{OLLAMA_API_KEY: sk-test}}\n");
    let slot = slot(&source, &BTreeMap::new(), CATALOG);
    let parameters = litellm_parameters(&base, None);
    let (names, wire) = listed(listener, ALL_TAGS, &slot, Call::Valid(None, &parameters)).await;
    assert!(wire.starts_with("GET /api/tags "));
    assert_eq!(names, ["ollama/llama3", "ollama/qwen"]);
    let cached = Listing::from(&slot.providers);
    assert_eq!(
        cached.valid_models(Some("ollama"), Some(&parameters)),
        Some(names)
    );
    assert_eq!(cached.valid_models(Some("unknown"), None), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_without_router() {
    let (listener, base) = loopback().await;
    let ambient = format!("{base}/ambient");
    let environment = env_map(&[
        ("OLLAMA_API_BASE", &ambient),
        ("OLLAMA_API_KEY", "sk-ambient"),
    ]);
    let slot = slot(&ollama_rows(&base, "/private"), &environment, CATALOG);
    let groups = IndexMap::new();
    let (names, wire) = listed(listener, ALL_TAGS, &slot, Call::Authorized(&groups)).await;
    assert_eq!(names, ["ollama/llama3", "ollama/qwen"]);
    assert!(wire.starts_with("GET /ambient/api/tags "));
    assert_eq!(authorization(&wire), ["Bearer sk-ambient"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_retry_error() {
    let (listener, base) = loopback().await;
    let source = format!(
        "{CHECKED}model_list:
  - model_name: local/*
    litellm_params: {{model: lemonade/*, api_base: '{base}/lemonade', api_key: sk-rejected}}
"
    );
    let state = installed(&source, BTreeMap::new());
    let mut server = JoinSet::new();
    let failure = Reply {
        status: 500,
        body: r#"{"error":"rejected Bearer sk-rejected"}"#,
    };
    server.spawn(serve_pair(listener, failure, LEMONADE_OK));
    let groups = IndexMap::new();
    let listing = request(&groups);
    let slot = &state.auth_model_lists;
    let (logs, guard) = capture_logs(tracing::Level::WARN);
    assert!(slot.authorized_models(&listing).unwrap().is_empty());
    drop(guard);
    let warning = logs.contents();
    assert!(warning.contains("provider=lemonade"));
    assert!(warning.contains("http_status"));
    assert!(warning.contains("status=500"));
    assert!(!warning.contains("sk-rejected"));
    assert_eq!(
        slot.authorized_models(&listing).unwrap(),
        ["local/test-model"]
    );
    let (failed, retried, _listener) = server.join_next().await.unwrap().unwrap();
    assert!(failed.starts_with("GET /lemonade/models "));
    assert_eq!(authorization(&failed), ["Bearer sk-rejected"]);
    assert!(retried.starts_with("GET /lemonade/models "));
}

#[tokio::test(start_paused = true)]
async fn deployment_rows_cache_expiry() {
    let slot = slot(
        &wildcard_source("openai/*", "openai/*"),
        &BTreeMap::new(),
        CATALOG,
    );
    let groups = IndexMap::new();
    let listing = request(&groups);
    yield_now().await;
    // The stateless OpenAI adapter returns an empty list once this entry expires.
    slot.providers
        .cache
        .lock()
        .unwrap()
        .set(
            ProviderId::Openai,
            Some(&LiteLlmParams::default()),
            &["cached".to_owned()],
        )
        .unwrap();
    advance(Duration::from_secs(1000)).await;
    assert_eq!(slot.authorized_models(&listing).unwrap(), ["openai/cached"]);
    advance(Duration::from_millis(1)).await;
    assert!(slot.authorized_models(&listing).unwrap().is_empty());
}

#[derive(Clone, Copy)]
enum Scenario {
    OllamaTags,
    OllamaExplicitBase,
    OllamaExplicitKey,
    OllamaOpenaiKey,
    OllamaUnreachable,
    LemonadeModels,
    OtherProvider,
}

// Every server's own model list endpoint, with the credentials the listing carries for it.
#[rstest]
#[case::ollama_tags(Scenario::OllamaTags, Reply { status: 200, body: TAGS }, &["ollama/llama3", "ollama/qwen"], "GET /api/tags ")]
#[case::ollama_explicit_base(Scenario::OllamaExplicitBase, Reply { status: 200, body: ONE_TAG }, &["ollama/llama3"], "GET /api/tags ")]
#[case::ollama_explicit_key(Scenario::OllamaExplicitKey, Reply { status: 200, body: ONE_TAG }, &["ollama/llama3"], "GET /api/tags ")]
#[case::ollama_openai_key(Scenario::OllamaOpenaiKey, Reply { status: 200, body: ONE_TAG }, &["ollama/llama3"], "GET /api/tags ")]
#[case::ollama_unreachable(Scenario::OllamaUnreachable, Reply { status: 500, body: r#"{"error":"no tags"}"# }, &["ollama/llama3"], "GET /api/tags ")]
#[case::lemonade_models(Scenario::LemonadeModels, Reply { status: 200, body: LEMONADE_MODELS }, &["lemonade/test-model"], "GET /models ")]
#[case::other_provider(Scenario::OtherProvider, Reply { status: 200, body: ONE_TAG }, &[], "GET  ")]
#[tokio::test(flavor = "multi_thread")]
async fn endpoint_listing(
    #[case] scenario: Scenario,
    #[case] reply: Reply,
    #[case] expected: &[&str],
    #[case] path: &str,
) {
    if matches!(scenario, Scenario::OtherProvider) {
        other_provider().await;
        return;
    }
    let (listener, base) = loopback().await;
    let (source, variables, key) = listing_setup(scenario, &base);
    let slot = slot(&source, &variables, CATALOG);
    let parameters = litellm_parameters(&base, key);
    let groups = IndexMap::new();
    let call = match scenario {
        Scenario::OllamaExplicitBase | Scenario::OllamaExplicitKey => {
            Call::Valid(Some("ollama"), &parameters)
        }
        Scenario::OllamaTags
        | Scenario::OllamaOpenaiKey
        | Scenario::OllamaUnreachable
        | Scenario::LemonadeModels
        | Scenario::OtherProvider => Call::Authorized(&groups),
    };
    let (models, wire) = listed(listener, reply, &slot, call).await;
    assert_eq!(models, expected);
    assert!(wire.starts_with(path), "{wire}");
    match key {
        Some(value) => assert!(
            wire.to_lowercase()
                .contains(&format!("authorization: bearer {value}")),
            "{wire}"
        ),
        None => assert!(!wire.to_lowercase().contains("authorization:"), "{wire}"),
    }
}

fn listing_setup(
    scenario: Scenario,
    base: &str,
) -> (String, BTreeMap<String, String>, Option<&'static str>) {
    match scenario {
        Scenario::OllamaExplicitBase => (
            CHECKED.to_owned(),
            env_map(&[("OLLAMA_API_KEY", "env-ollama-key")]),
            None,
        ),
        Scenario::OllamaExplicitKey => (CHECKED.to_owned(), BTreeMap::new(), Some("sk-explicit")),
        Scenario::OllamaOpenaiKey => (
            OPENAI_KEY_SOURCE.to_owned(),
            env_map(&[("OLLAMA_API_BASE", base)]),
            None,
        ),
        Scenario::LemonadeModels => (
            wildcard_source("lemonade/*", "lemonade/test-model"),
            env_map(&[("LEMONADE_API_BASE", base)]),
            None,
        ),
        Scenario::OllamaTags | Scenario::OllamaUnreachable | Scenario::OtherProvider => (
            wildcard_source("ollama/*", "ollama/llama3"),
            env_map(&[("OLLAMA_API_BASE", base)]),
            None,
        ),
    }
}

async fn other_provider() {
    let (listener, _base) = loopback().await;
    let slot = slot(
        &wildcard_source("openai/*", "openai/gpt-4o"),
        &BTreeMap::new(),
        CATALOG,
    );
    let groups = IndexMap::new();
    let models = slot
        .authorized_models(&request(&groups))
        .expect("the listing");
    assert!(models.is_empty(), "{models:?}");
    if timeout(Duration::from_millis(200), listener.accept())
        .await
        .is_ok()
    {
        panic!("the openai listing asked an endpoint");
    }
}

#[tokio::test]
async fn auth_model_lists_follows_a_swapped_cost_map() {
    let first = r#"{"first-listed-model": {"litellm_provider": "openai", "mode": "chat"}}"#;
    let slot = slot("model_list: []\n", &BTreeMap::new(), first);
    let before = Listing::from(&slot.providers)
        .valid_models(Some("openai"), None)
        .expect("openai is a known provider");
    assert_eq!(before, ["first-listed-model"]);
    slot.sets.model_cost.store(snapshot_over(
        r#"{"second-listed-model": {"litellm_provider": "openai", "mode": "chat"}}"#,
    ));
    let after = Listing::from(&slot.providers)
        .valid_models(Some("openai"), None)
        .expect("openai is a known provider");
    assert!(
        after.contains(&"second-listed-model".to_owned()),
        "{after:?}"
    );
    assert!(
        after.contains(&"first-listed-model".to_owned()),
        "{after:?}"
    );
}
