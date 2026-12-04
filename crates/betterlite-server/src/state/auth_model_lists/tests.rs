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
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::Slot;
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
enum Call<'a> {
    Authorized(&'a IndexMap<String, Vec<String>>),
    Valid(Option<&'a str>, &'a ModelParameters),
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
    let catalog =
        ModelCatalog::parse(catalog.as_bytes(), UnknownFields::Warn).expect("the catalog");
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the client");
    let shared = shared(Arc::new(catalog), client, environment.clone()).expect("the shared state");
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
#[case::ollama_tags(Scenario::OllamaTags)]
#[case::ollama_explicit_base(Scenario::OllamaExplicitBase)]
#[case::ollama_explicit_key(Scenario::OllamaExplicitKey)]
#[case::ollama_openai_key(Scenario::OllamaOpenaiKey)]
#[case::ollama_unreachable(Scenario::OllamaUnreachable)]
#[case::lemonade_models(Scenario::LemonadeModels)]
#[case::other_provider(Scenario::OtherProvider)]
#[tokio::test(flavor = "multi_thread")]
async fn endpoint_listing(#[case] scenario: Scenario) {
    match scenario {
        Scenario::OllamaTags
        | Scenario::OllamaExplicitBase
        | Scenario::OllamaExplicitKey
        | Scenario::OllamaOpenaiKey
        | Scenario::OllamaUnreachable => ollama_listing(scenario).await,
        Scenario::LemonadeModels | Scenario::OtherProvider => other_listing(scenario).await,
    }
}

async fn ollama_listing(scenario: Scenario) {
    match scenario {
        Scenario::OllamaTags => {
            let (listener, base) = loopback().await;
            let variables = env_map(&[("OLLAMA_API_BASE", base.as_str())]);
            let slot = slot(
                &wildcard_source("ollama/*", "ollama/llama3"),
                &variables,
                CATALOG,
            );
            let groups = IndexMap::new();
            let reply = Reply {
                status: 200,
                body: TAGS,
            };
            let (models, wire) = listed(listener, reply, &slot, Call::Authorized(&groups)).await;
            assert_eq!(models, ["ollama/llama3", "ollama/qwen"].map(str::to_owned));
            assert!(wire.starts_with("GET /api/tags "), "{wire}");
            assert!(!wire.to_lowercase().contains("authorization:"), "{wire}");
        }
        Scenario::OllamaExplicitBase => {
            let (listener, base) = loopback().await;
            let variables = env_map(&[("OLLAMA_API_KEY", "env-ollama-key")]);
            let slot = slot(CHECKED, &variables, CATALOG);
            let parameters = litellm_parameters(&base, None);
            let reply = Reply {
                status: 200,
                body: ONE_TAG,
            };
            let (models, wire) = listed(
                listener,
                reply,
                &slot,
                Call::Valid(Some("ollama"), &parameters),
            )
            .await;
            assert_eq!(models, ["ollama/llama3"].map(str::to_owned));
            assert!(wire.starts_with("GET /api/tags "), "{wire}");
            // the explicit base without its own key drops the environment's OLLAMA_API_KEY
            assert!(!wire.to_lowercase().contains("authorization:"), "{wire}");
        }
        Scenario::OllamaExplicitKey => {
            let (listener, base) = loopback().await;
            let slot = slot(CHECKED, &BTreeMap::new(), CATALOG);
            let parameters = litellm_parameters(&base, Some("sk-explicit"));
            let reply = Reply {
                status: 200,
                body: ONE_TAG,
            };
            let (models, wire) = listed(
                listener,
                reply,
                &slot,
                Call::Valid(Some("ollama"), &parameters),
            )
            .await;
            assert_eq!(models, ["ollama/llama3"].map(str::to_owned));
            assert!(
                wire.to_lowercase()
                    .contains("authorization: bearer sk-explicit"),
                "{wire}"
            );
        }
        Scenario::OllamaOpenaiKey => {
            let (listener, base) = loopback().await;
            let variables = env_map(&[("OLLAMA_API_BASE", base.as_str())]);
            let slot = slot(OPENAI_KEY_SOURCE, &variables, CATALOG);
            let groups = IndexMap::new();
            let reply = Reply {
                status: 200,
                body: ONE_TAG,
            };
            let (models, wire) = listed(listener, reply, &slot, Call::Authorized(&groups)).await;
            assert_eq!(models, ["ollama/llama3"].map(str::to_owned));
            // litellm_settings.openai_key never reaches an Ollama server
            assert!(!wire.to_lowercase().contains("authorization:"), "{wire}");
        }
        Scenario::OllamaUnreachable => {
            let (listener, base) = loopback().await;
            let variables = env_map(&[("OLLAMA_API_BASE", base.as_str())]);
            let slot = slot(
                &wildcard_source("ollama/*", "ollama/llama3"),
                &variables,
                CATALOG,
            );
            let groups = IndexMap::new();
            let reply = Reply {
                status: 500,
                body: r#"{"error":"no tags"}"#,
            };
            let (models, wire) = listed(listener, reply, &slot, Call::Authorized(&groups)).await;
            assert_eq!(models, ["ollama/llama3"].map(str::to_owned));
            assert!(wire.starts_with("GET /api/tags "), "{wire}");
        }
        Scenario::LemonadeModels | Scenario::OtherProvider => {}
    }
}

async fn other_listing(scenario: Scenario) {
    match scenario {
        Scenario::LemonadeModels => {
            let (listener, base) = loopback().await;
            let variables = env_map(&[("LEMONADE_API_BASE", base.as_str())]);
            let slot = slot(
                &wildcard_source("lemonade/*", "lemonade/test-model"),
                &variables,
                CATALOG,
            );
            let groups = IndexMap::new();
            let reply = Reply {
                status: 200,
                body: LEMONADE_MODELS,
            };
            let (models, wire) = listed(listener, reply, &slot, Call::Authorized(&groups)).await;
            assert_eq!(models, ["lemonade/test-model"].map(str::to_owned));
            assert!(wire.starts_with("GET /models "), "{wire}");
            // the default sentinel key is not a credential
            assert!(!wire.to_lowercase().contains("authorization:"), "{wire}");
        }
        Scenario::OtherProvider => {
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
        Scenario::OllamaTags
        | Scenario::OllamaExplicitBase
        | Scenario::OllamaExplicitKey
        | Scenario::OllamaOpenaiKey
        | Scenario::OllamaUnreachable => {}
    }
}
