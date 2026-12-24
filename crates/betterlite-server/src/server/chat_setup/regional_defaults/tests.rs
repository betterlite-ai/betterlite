#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::vertex_embedding_dispatch::{PinParams, Settings};
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::vertex::VertexEntry;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::operation::OperationRequest;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::ExposeSecret;
use tokio_util::task::TaskTracker;

use super::chat_executor;
use super::provider_call::{vertex_entry, vertex_operation};
use super::vertex_embedding::{apply_pins, media_clock, vertex_chat_runtime};

const DEPLOYMENTS: &str = "\
model_list:
  - model_name: normal
    litellm_params:
      model: vertex_ai/gemini-2.5-flash
  - model_name: beta
    litellm_params:
      model: vertex_ai_beta/gemini-2.5-flash
  - model_name: plain
    litellm_params:
      model: openai/gpt-4o
";

fn load(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the config")
}

fn executor(config: &Config) -> ChatExecutor {
    chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).expect("the executor")
}

fn text(value: &str) -> Json {
    Json::Text(String::from(value))
}

fn pins(entries: &[(&str, Json)]) -> PinParams {
    PinParams(
        entries
            .iter()
            .map(|(name, value)| (String::from(*name), value.clone()))
            .collect(),
    )
}

fn credential(deployment: &ChatDeployment) -> Option<&str> {
    deployment
        .vertex_credentials
        .as_ref()
        .map(ExposeSecret::expose_secret)
}

fn chain() -> AwsCredentialChain {
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the client");
    AwsCredentialChain::from_environment(
        BTreeMap::new(),
        &client,
        Arc::new(SecretLookup::environment_only()),
    )
    .expect("the chain")
}

// get_llm_provider splits the model_list model at its first slash and picks main.py's entry by that slug.
#[test]
fn the_model_slug_chooses_the_vertex_entry() {
    let config = load(DEPLOYMENTS);
    let chat = executor(&config);
    let entries: Vec<Option<VertexEntry>> = chat.deployments.iter().map(vertex_entry).collect();
    assert_eq!(
        entries,
        vec![Some(VertexEntry::Normal), Some(VertexEntry::Beta), None]
    );
}

// The chat route hands the provider the call's own api_base only when the deployment wrote one.
#[test]
fn vertex_operation_copies_the_deployment_and_its_explicit_base() {
    let config = load(
        "model_list:\n  - model_name: g\n    litellm_params:\n      model: vertex_ai/gemini-2.5-flash\n      api_base: 'https://vertex.example/v1'\n",
    );
    let chat = executor(&config);
    let request: ChatRequest =
        serde_json::from_str("{\"model\":\"g\",\"messages\":[]}").expect("the request");
    let Some(OperationRequest::VertexAi(operation)) = vertex_operation(
        &chat,
        &chat.deployments[0],
        &request,
        String::from("vertex_ai/gemini-2.5-flash"),
    ) else {
        panic!("a vertex_ai deployment builds the vertex operation");
    };
    assert_eq!(operation.call.entry, VertexEntry::Normal);
    assert_eq!(operation.call.model, "vertex_ai/gemini-2.5-flash");
    assert_eq!(
        operation.call.api_base.as_deref(),
        Some("https://vertex.example/v1")
    );
}

// main.py's embedding aliases: the primary credential wins, the secondary stands in when it is absent, and the other providers keep no pin.
#[test]
fn the_pins_fill_the_matching_deployment_fields() {
    let deployments = pinned_deployments();
    #[rustfmt::skip]
    let expected: [PinView<'_>; 3] = [
        (Some("proj-a"), Some("vertex_project"), Some(("vertex_ai_project", "proj-a-secondary")), Some("loc-a"), Some("vertex_location"), Some(("vertex_ai_location", "loc-a-secondary")), Some("primary-creds"), Some("vertex_credentials"), Some(("vertex_ai_credentials", "secondary-creds"))),
        (Some("proj-b"), Some("vertex_ai_project"), None, None, None, None, Some("beta-creds"), Some("vertex_ai_credentials"), None),
        (None, None, None, None, None, None, None, None, None),
    ];
    #[rustfmt::skip]
    let actual: Vec<PinView<'_>> = deployments.iter().map(|deployment| (
        deployment.vertex_project.as_deref(),
        deployment.vertex_project_alias,
        deployment.vertex_project_secondary.as_ref().map(|(name, value)| (*name, value.as_str())),
        deployment.vertex_location.as_deref(),
        deployment.vertex_location_alias,
        deployment.vertex_location_secondary.as_ref().map(|(name, value)| (*name, value.as_str())),
        credential(deployment),
        deployment.vertex_credentials_alias,
        deployment.vertex_credentials_secondary.as_ref().map(|(name, value)| (*name, value.expose_secret())),
    )).collect();
    assert_eq!(actual, expected);
    assert_eq!(
        deployments[0].base_model,
        Some(text("vertex_ai/gemini-2.5-pro"))
    );
    assert!(deployments[1].base_model.is_none());
    assert!(deployments[2].base_model.is_none());
}

type PinView<'pin> = (
    Option<&'pin str>,
    Option<&'pin str>,
    Option<(&'pin str, &'pin str)>,
    Option<&'pin str>,
    Option<&'pin str>,
    Option<(&'pin str, &'pin str)>,
    Option<&'pin str>,
    Option<&'pin str>,
    Option<(&'pin str, &'pin str)>,
);

fn pinned_deployments() -> Vec<ChatDeployment> {
    let config = load(DEPLOYMENTS);
    let chat = executor(&config);
    let embedding = Settings {
        project: None,
        credentials: None,
        api_base: None,
        default_thinking_level_low: None,
        deployments: vec![
            pins(&[
                ("vertex_project", text("proj-a")),
                ("vertex_ai_project", text("proj-a-secondary")),
                ("vertex_location", text("loc-a")),
                ("vertex_ai_location", text("loc-a-secondary")),
                ("vertex_credentials", text("primary-creds")),
                ("vertex_ai_credentials", text("secondary-creds")),
                ("base_model", text("vertex_ai/gemini-2.5-pro")),
            ]),
            pins(&[
                ("vertex_ai_project", text("proj-b")),
                ("vertex_ai_credentials", text("beta-creds")),
            ]),
            pins(&[]),
        ],
    };
    let mut deployments = chat.deployments;
    apply_pins(&mut deployments, &embedding);
    deployments
}

// A zero clock would keep the media cache's 600-second entries forever, so the fetcher reads the wall clock.
#[test]
fn the_media_cache_clock_reads_the_wall_clock() {
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs_f64();
    let clock = media_clock();
    let read = clock();
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs_f64();
    assert!(read >= before);
    assert!(read <= after);
    assert!(read > 0.0_f64);
}

// A config without a vertex_ai deployment builds no credential, cache or tokenizer state for chat.
#[test]
fn a_vertex_deployment_builds_the_chat_runtime() {
    let config = load(DEPLOYMENTS);
    let chat = executor(&config);
    let runtime = vertex_chat_runtime(
        &config,
        &chat,
        &TaskTracker::new(),
        &chain(),
        Arc::new(config.sections.user_url_policy.clone()),
    )
    .expect("the runtime");
    assert!(runtime.is_some());
    let plain = load(
        "model_list:\n  - model_name: plain\n    litellm_params:\n      model: openai/gpt-4o\n",
    );
    let plain_chat = executor(&plain);
    let plain_runtime = vertex_chat_runtime(
        &plain,
        &plain_chat,
        &TaskTracker::new(),
        &chain(),
        Arc::new(plain.sections.user_url_policy.clone()),
    )
    .expect("the runtime check");
    assert!(plain_runtime.is_none());
}
