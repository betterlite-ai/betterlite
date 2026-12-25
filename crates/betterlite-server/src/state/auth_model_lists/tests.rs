#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_auth::auth_model_lists::complete_list::{ListingFlags, ListingRequest};
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::Slot;
use crate::routes::tests::snapshot_over;
use crate::server::shared_state::shared;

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
async fn serve_once(listener: TcpListener, reply: Reply) -> String {
    let Ok(Ok((mut socket, _))) = timeout(Duration::from_secs(5), listener.accept()).await else {
        return String::new();
    };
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
    server.spawn(serve_once(listener, reply));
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

// Holds the shared cache on a blocking thread until a runtime task sends the release, ten seconds at most.
fn hold_cache(held: &Slot, locked: oneshot::Sender<()>, release: &Receiver<()>) -> bool {
    let cache = held
        .providers
        .cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    locked.send(()).expect("the test waits for the lock");
    let released = release.recv_timeout(Duration::from_secs(10)).is_ok();
    drop(cache);
    released
}

// A listing that finds the cache held hands its worker's core on, so the only worker still runs the task that frees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_listing_waiting_on_the_cache_leaves_the_worker_free() {
    let catalog = r#"{"first-listed-model": {"litellm_provider": "openai", "mode": "chat"}}"#;
    let listing = Arc::new(slot("model_list: []\n", &BTreeMap::new(), catalog));
    let (locked_tx, locked) = oneshot::channel();
    let (release_tx, release_rx) = sync_channel(1);
    let mut holder = JoinSet::new();
    let held = Arc::clone(&listing);
    holder.spawn_blocking(move || hold_cache(&held, locked_tx, &release_rx));
    locked.await.expect("the cache is held");
    let mut listings = JoinSet::new();
    let waiting = Arc::clone(&listing);
    listings.spawn(async move { waiting.providers.valid_models(Some("openai"), None) });
    let mut releases = JoinSet::new();
    releases.spawn(async move { release_tx.try_send(()).is_ok() });
    let released = holder.join_next().await.expect("the holder task");
    assert!(
        released.expect("the holder"),
        "the release task waited behind the listing on the only worker"
    );
    let models = listings.join_next().await.expect("the listing task");
    let names = models
        .expect("the listing")
        .expect("openai is a known provider");
    assert_eq!(names, ["first-listed-model"]);
    let sent = releases.join_next().await.expect("the release task");
    assert!(sent.expect("the release"));
}

const TAGS_REPLY: Reply = Reply {
    status: 200,
    body: TAGS,
};
const PRIVATE_REPLY: Reply = Reply {
    status: 200,
    body: r#"{"models":[{"name":"vicuna"}]}"#,
};

// Two ollama/* deployments on two servers: the first with its own base and no key, the second under /private with a key.
fn two_servers(first: &str, second: &str) -> String {
    format!(
        "{CHECKED}model_list:\n  - model_name: 'ollama/*'\n    litellm_params: {{model: 'ollama/*', api_base: '{first}'}}\n    model_info: {{id: first-tags}}\n  - model_name: 'ollama/*'\n    litellm_params: {{model: 'ollama/*', api_base: '{second}/private', api_key: sk-explicit}}\n    model_info: {{id: private-tags}}\n"
    )
}

// The slot once start installed the router from the same config; the loaded Config drops here, not across the listing's awaits.
fn routed(source: &str) -> Slot {
    let environment = env_map(&[("OLLAMA_API_KEY", "sk-ambient")]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .expect("the config");
    let built = slot(source, &environment, CATALOG);
    let installed = built
        .router
        .install_from_config(&config, false, RouterConstruction::default());
    assert!(installed.expect("the router builds"));
    built
}

// One listing over both servers: the routed slot, the joined list and the request heads, the first server's first.
async fn rows_listed() -> (Slot, Vec<String>, Vec<String>) {
    let (first, first_base) = loopback().await;
    let (second, second_base) = loopback().await;
    let listing = routed(&two_servers(&first_base, &second_base));
    let mut mocks = JoinSet::new();
    mocks.spawn(serve_once(first, TAGS_REPLY));
    mocks.spawn(serve_once(second, PRIVATE_REPLY));
    let groups = IndexMap::new();
    let models = listing
        .authorized_models(&request(&groups))
        .expect("the listing");
    let mut heads = Vec::new();
    while let Some(joined) = mocks.join_next().await {
        heads.push(joined.expect("the mock server").to_lowercase());
    }
    heads.sort();
    (listing, models, heads)
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_ask_each_server_with_its_own_base_and_key() {
    let (_slot, models, heads) = rows_listed().await;
    assert_eq!(models, ["ollama/llama3", "ollama/qwen", "ollama/vicuna"]);
    assert!(heads[0].starts_with("get /api/tags "), "{heads:?}");
    assert!(!heads[0].contains("authorization:"), "{heads:?}");
    assert!(heads[1].starts_with("get /private/api/tags "), "{heads:?}");
    assert!(
        heads[1].contains("authorization: bearer sk-explicit"),
        "{heads:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_reuse_each_server_list_inside_the_ttl() {
    let (routed, kept, _heads) = rows_listed().await;
    // both servers are closed now, so only the kept answers still list the private server's model
    let groups = IndexMap::new();
    let again = routed
        .authorized_models(&request(&groups))
        .expect("the second listing");
    assert_eq!(again, kept);
}

#[tokio::test(flavor = "multi_thread")]
async fn deployment_rows_without_a_router_expand_once_from_the_environment() {
    let (ambient, ambient_base) = loopback().await;
    let (row, row_base) = loopback().await;
    let environment = env_map(&[("OLLAMA_API_BASE", ambient_base.as_str())]);
    let slot = slot(&two_servers(&row_base, &row_base), &environment, CATALOG);
    let groups = IndexMap::new();
    let (models, wire) = listed(ambient, TAGS_REPLY, &slot, Call::Authorized(&groups)).await;
    assert_eq!(models, ["ollama/llama3", "ollama/qwen"]);
    assert!(wire.starts_with("GET /api/tags "), "{wire}");
    let reached = timeout(Duration::from_millis(200), row.accept()).await;
    assert!(reached.is_err(), "a deployment row's server was asked");
}
