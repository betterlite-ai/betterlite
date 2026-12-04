#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_config::types::ModelDeployment;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_provider::regional_host_dispatch::gateway::Regional;
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use super::apply_regional_defaults;

fn resolved() -> ChatDeployment {
    ChatDeployment {
        vertex_project: None,
        vertex_location: None,
        vertex_credentials: None,
        model_group: String::from("g"),
        litellm_model: String::from("minimax/MiniMax-M2"),
        provider: Provider::Unsupported {
            model: String::from("minimax/MiniMax-M2"),
        },
        api_base: String::from("https://api.openai.com/v1"),
        endpoint: Url::parse("https://api.openai.com/v1/chat/completions").expect("the endpoint"),
        authorization: Some(SecretString::from("Basic openai")),
        api_key: Some(SecretString::from("openai-key")),
        organization: Some(String::from("openai-org")),
        timeout: Duration::from_secs(30),
        timeout_seconds: 30.0,
        model_id: String::from("dep"),
        weight: 0,
        rpm: 0,
        tpm: 0,
        global_drop_params: false,
        drop_policy: DeploymentDropPolicy::default(),
    }
}

fn deployments(source: &str) -> Vec<ModelDeployment> {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the config")
    .model_list
}

// _complete_minimax reads the deployment's own key and base, never the OpenAI chain resolve_with filled.
#[test]
fn a_minimax_deployment_keeps_only_its_own_key_and_no_openai_base() {
    let entries = deployments(
        "model_list:\n  - {model_name: g, litellm_params: {model: minimax/MiniMax-M2}}\n",
    );
    let mut chat = resolved();
    apply_regional_defaults(&mut chat, &entries[0], Regional::Minimax, None);
    assert!(chat.api_key.is_none());
    assert!(chat.organization.is_none());
    assert!(chat.authorization.is_none());
    assert_eq!(chat.api_base, "");
}

// get_llm_provider gives a GigaChat deployment without a base GIGACHAT_API_BASE and then the Sber URL.
#[test]
fn a_gigachat_deployment_without_a_base_takes_the_sber_url() {
    let entries = deployments(
        "model_list:\n  - {model_name: g, litellm_params: {model: gigachat/GigaChat-2}}\n",
    );
    let mut chat = resolved();
    apply_regional_defaults(&mut chat, &entries[0], Regional::Gigachat, None);
    assert_eq!(chat.api_base, "https://gigachat.devices.sberbank.ru/api/v1");
    assert!(chat.api_key.is_none());
}

// A deployment with its own base keeps it, its userinfo header included, and takes its own key.
#[test]
fn a_deployment_with_its_own_base_keeps_it_and_takes_its_own_key() {
    let entries = deployments(
        "model_list:\n  - {model_name: g, litellm_params: {model: minimax/MiniMax-M2, api_base: 'https://minimax.example/v1', api_key: own-key}}\n",
    );
    let mut chat = resolved();
    chat.api_base = String::from("https://minimax.example/v1");
    apply_regional_defaults(&mut chat, &entries[0], Regional::Minimax, None);
    assert_eq!(chat.api_base, "https://minimax.example/v1");
    assert!(chat.authorization.is_some());
    let key = chat.api_key.as_ref().expect("the deployment key");
    assert_eq!(key.expose_secret(), "own-key");
}
