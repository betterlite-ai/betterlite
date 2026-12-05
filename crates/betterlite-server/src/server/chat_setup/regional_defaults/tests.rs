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
    assert_primary_pins(&deployments);
    assert_credential_pins(&deployments);
    assert_secondary_pins(&deployments);
    assert_unpinned(&deployments);
}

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

fn assert_primary_pins(deployments: &[ChatDeployment]) {
    assert_eq!(deployments[0].vertex_project.as_deref(), Some("proj-a"));
    assert_eq!(deployments[0].vertex_project_alias, Some("vertex_project"));
    assert_eq!(
        deployments[0].vertex_project_secondary,
        Some(("vertex_ai_project", String::from("proj-a-secondary")))
    );
    assert_eq!(deployments[0].vertex_location.as_deref(), Some("loc-a"));
    assert_eq!(
        deployments[0].vertex_location_alias,
        Some("vertex_location")
    );
    assert_eq!(
        deployments[0].vertex_location_secondary,
        Some(("vertex_ai_location", String::from("loc-a-secondary")))
    );
}

fn assert_credential_pins(deployments: &[ChatDeployment]) {
    assert_eq!(credential(&deployments[0]), Some("primary-creds"));
    assert_eq!(
        deployments[0].vertex_credentials_alias,
        Some("vertex_credentials")
    );
    assert_eq!(
        deployments[0]
            .vertex_credentials_secondary
            .as_ref()
            .map(|(name, value)| (*name, value.expose_secret())),
        Some(("vertex_ai_credentials", "secondary-creds"))
    );
    assert_eq!(
        deployments[0].base_model,
        Some(text("vertex_ai/gemini-2.5-pro"))
    );
}

fn assert_secondary_pins(deployments: &[ChatDeployment]) {
    assert_eq!(deployments[1].vertex_project.as_deref(), Some("proj-b"));
    assert_eq!(
        deployments[1].vertex_project_alias,
        Some("vertex_ai_project")
    );
    assert!(deployments[1].vertex_project_secondary.is_none());
    assert_eq!(credential(&deployments[1]), Some("beta-creds"));
    assert_eq!(
        deployments[1].vertex_credentials_alias,
        Some("vertex_ai_credentials")
    );
    assert!(deployments[1].vertex_credentials_secondary.is_none());
}

fn assert_unpinned(deployments: &[ChatDeployment]) {
    assert!(deployments[2].vertex_project.is_none());
    assert!(deployments[2].vertex_project_secondary.is_none());
    assert!(credential(&deployments[2]).is_none());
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
    let runtime =
        vertex_chat_runtime(&config, &chat, &TaskTracker::new(), &chain()).expect("the runtime");
    assert!(runtime.is_some());
    let plain = load(
        "model_list:\n  - model_name: plain\n    litellm_params:\n      model: openai/gpt-4o\n",
    );
    let plain_chat = executor(&plain);
    let plain_runtime = vertex_chat_runtime(&plain, &plain_chat, &TaskTracker::new(), &chain())
        .expect("the runtime check");
    assert!(plain_runtime.is_none());
}
