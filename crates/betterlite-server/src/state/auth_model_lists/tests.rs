#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::auth_model_lists::complete_list::{ListingFlags, ListingRequest};
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::available_models::parameters::LiteLlmParams;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinSet, yield_now};
use tokio::time::{advance, timeout};

use super::Slot;
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::{snapshot_over, state_for};
use crate::server::shared_state::shared;
use crate::state::ServerState;

const CATALOG: &str = r#"{"ollama/llama3": {"litellm_provider": "ollama"}}"#;
const TAGS: &str =
    r#"{"models":[{"name":"qwen"},{"name":"llama3"},{"name":"llama3"},{"name":"ollama/qwen"}]}"#;
const ONE_TAG: &str = r#"{"models":[{"name":"llama3"}]}"#;
const LEMONADE_MODELS: &str = r#"{"data":[{"id":"test-model"}]}"#;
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
        Call::Valid(provider, parameters) => slot
            .providers
            .valid_models(provider, Some(parameters))
            .expect("the ollama listing"),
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
    let first = Reply {
        status: 200,
        body: TAGS,
    };
    let second = Reply {
        status: 200,
        body: r#"{"models":[{"name":"llama3"},{"name":"falcon"}]}"#,
    };
    server.spawn(serve_pair(listener, first, second));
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
    let first = Reply {
        status: 200,
        body: ONE_TAG,
    };
    let second = Reply {
        status: 200,
        body: TAGS,
    };
    let mut server = JoinSet::new();
    server.spawn(serve_pair(listener, first, second));
    let groups = IndexMap::new();
    let listing = request(&groups);
    let slot = &state.auth_model_lists;
    let names = slot.authorized_models(&listing).unwrap();
    assert_eq!(names, ["ollama/llama3", "ollama/llama3", "ollama/qwen"]);
    let (low, high, pending) = server.join_next().await.unwrap().unwrap();
    assert!(low.starts_with("GET /api/tags "));
    assert!(high.starts_with("GET /api/tags "));
    assert_eq!(authorization(&low), ["Bearer sk-same"]);
    assert_eq!(authorization(&high), ["Bearer sk-same"]);
    assert_eq!(slot.authorized_models(&listing).unwrap(), names);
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
    let reply = Reply {
        status: 200,
        body: TAGS,
    };
    let call = Call::Authorized(&groups);
    let (names, wire) = listed(listener, reply, &state.auth_model_lists, call).await;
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

fn start_listing(
    tasks: &mut JoinSet<Vec<String>>,
    slot: &Slot,
    provider: &'static str,
    parameters: ModelParameters,
) {
    let providers = Arc::clone(&slot.providers);
    tasks.spawn_blocking(move || {
        providers
            .valid_models(Some(provider), Some(&parameters))
            .unwrap()
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_concurrent() {
    let slot = slot(CHECKED, &BTreeMap::new(), CATALOG);
    let (fast, base) = loopback().await;
    let cached = litellm_parameters(&base, None);
    let reply = Reply {
        status: 200,
        body: TAGS,
    };
    let call = Call::Valid(Some("ollama"), &cached);
    let (warm, _) = listed(fast, reply, &slot, call).await;
    assert_eq!(warm, ["ollama/llama3", "ollama/qwen"]);

    let (slow, url) = loopback().await;
    let parameters = litellm_parameters(&url, None);
    let mut misses = JoinSet::new();
    start_listing(&mut misses, &slot, "lemonade", parameters.clone());
    let (socket, _) = timeout(Duration::from_secs(5), slow.accept())
        .await
        .unwrap()
        .unwrap();
    start_listing(&mut misses, &slot, "lemonade", parameters);
    let mut hits = JoinSet::new();
    start_listing(&mut hits, &slot, "ollama", cached);
    let hit = timeout(Duration::from_secs(2), hits.join_next()).await;
    let duplicate = timeout(Duration::from_millis(100), slow.accept()).await;
    drop(slow);
    let success = Reply {
        status: 200,
        body: LEMONADE_MODELS,
    };
    assert!(respond(socket, success).await.starts_with("GET /models "));
    assert_eq!(hit.unwrap().unwrap().unwrap(), warm);
    duplicate.unwrap_err();
    let first = misses.join_next().await.unwrap().unwrap();
    assert_eq!(first, ["lemonade/test-model"]);
    assert_eq!(misses.join_next().await.unwrap().unwrap(), first);
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_inferred_hit() {
    let (listener, base) = loopback().await;
    let source = format!("{CHECKED}environment_variables: {{OLLAMA_API_KEY: sk-test}}\n");
    let slot = slot(&source, &BTreeMap::new(), CATALOG);
    let parameters = litellm_parameters(&base, None);
    let reply = Reply {
        status: 200,
        body: TAGS,
    };
    let (names, wire) = listed(listener, reply, &slot, Call::Valid(None, &parameters)).await;
    assert!(wire.starts_with("GET /api/tags "));
    assert_eq!(names, ["ollama/llama3", "ollama/qwen"]);
    assert_eq!(
        slot.providers
            .valid_models(Some("ollama"), Some(&parameters)),
        Some(names)
    );
    assert_eq!(slot.providers.valid_models(Some("unknown"), None), None);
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
    let reply = Reply {
        status: 200,
        body: TAGS,
    };
    let (names, wire) = listed(listener, reply, &slot, Call::Authorized(&groups)).await;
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
    litellm_params: {{model: lemonade/*, api_base: '{base}/lemonade'}}
"
    );
    let state = installed(&source, BTreeMap::new());
    let mut server = JoinSet::new();
    let failure = Reply {
        status: 500,
        body: "{}",
    };
    let success = Reply {
        status: 200,
        body: LEMONADE_MODELS,
    };
    server.spawn(serve_pair(listener, failure, success));
    let groups = IndexMap::new();
    let listing = request(&groups);
    let slot = &state.auth_model_lists;
    assert!(slot.authorized_models(&listing).unwrap().is_empty());
    assert_eq!(
        slot.authorized_models(&listing).unwrap(),
        ["local/test-model"]
    );
    let (failed, retried, _listener) = server.join_next().await.unwrap().unwrap();
    assert!(failed.starts_with("GET /lemonade/models "));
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
    let before = slot
        .providers
        .valid_models(Some("openai"), None)
        .expect("openai is a known provider");
    assert_eq!(before, ["first-listed-model"]);
    slot.sets.model_cost.store(snapshot_over(
        r#"{"second-listed-model": {"litellm_provider": "openai", "mode": "chat"}}"#,
    ));
    let after = slot
        .providers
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
