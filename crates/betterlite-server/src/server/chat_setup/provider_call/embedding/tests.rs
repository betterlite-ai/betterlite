#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::prepared::deployment::Deployment;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::ExposeSecret;

use crate::server::chat_setup::chat_executor;

use super::studio_embedding_settings;

const GEMINI_EMBEDDING: &str =
    "model_list:\n  - model_name: g\n    litellm_params:\n      model: gemini/text-embedding-004\n";

fn gemini_embedding(
    environment: &BTreeMap<String, String>,
    litellm_settings: Option<&str>,
    params: &str,
) -> (ChatExecutor, Deployment) {
    let settings =
        litellm_settings.map_or_else(String::new, |text| format!("litellm_settings:\n{text}"));
    let source = format!("{settings}{GEMINI_EMBEDDING}{params}");
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .unwrap();
    let executor = chat_executor(&config, environment, StdRng::seed_from_u64(3)).unwrap();
    let inputs = Deployment::from_chat(&executor.deployments[0]);
    (executor, inputs)
}

// main.py's gemini embedding key: the explicit key, GOOGLE_API_KEY or GEMINI_API_KEY, litellm.api_key
#[test]
fn a_gemini_embedding_takes_the_google_key_before_the_gemini_key_and_the_environment_base() {
    let environment = BTreeMap::from([
        (String::from("GOOGLE_API_KEY"), String::from("google-key")),
        (String::from("GEMINI_API_KEY"), String::from("gemini-key")),
        (
            String::from("GEMINI_API_BASE"),
            String::from("https://env.example"),
        ),
    ]);
    let (executor, mut inputs) = gemini_embedding(&environment, None, "");
    assert!(inputs.api_key.is_none());
    assert!(inputs.api_base.is_empty());
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("google-key")
    );
    assert_eq!(inputs.api_base, "https://env.example");
}

#[test]
fn a_gemini_embedding_falls_back_to_the_gemini_key() {
    let environment =
        BTreeMap::from([(String::from("GEMINI_API_KEY"), String::from("gemini-key"))]);
    let (executor, mut inputs) = gemini_embedding(&environment, None, "");
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("gemini-key")
    );
}

// litellm_settings.api_key is litellm.api_key, the last key before the Studio call fails
#[test]
fn a_gemini_embedding_takes_litellm_settings_api_key_without_an_environment_key() {
    let environment = BTreeMap::new();
    let (executor, mut inputs) =
        gemini_embedding(&environment, Some("  api_key: settings-key\n"), "");
    assert!(inputs.api_key.is_none());
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("settings-key")
    );
}

// the deployment's own api_base is first in main.py's chain, so the environment base never overwrites it
#[test]
fn an_explicit_deployment_base_beats_the_environment_base() {
    let environment = BTreeMap::from([
        (String::from("GEMINI_API_KEY"), String::from("gemini-key")),
        (
            String::from("GEMINI_API_BASE"),
            String::from("https://env.example"),
        ),
    ]);
    let (executor, mut inputs) = gemini_embedding(
        &environment,
        None,
        "      api_base: https://deployment.example\n",
    );
    assert_eq!(inputs.api_base, "https://deployment.example");
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(inputs.api_base, "https://deployment.example");
}

#[test]
fn studio_embeddings_ignore_palm_and_empty_environment_keys() {
    let environment = BTreeMap::from([
        (String::from("GOOGLE_API_KEY"), String::new()),
        (String::from("GEMINI_API_KEY"), String::new()),
        (String::from("PALM_API_KEY"), String::from("palm-key")),
    ]);
    let (executor, mut inputs) = gemini_embedding(&environment, None, "");
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert!(inputs.api_key.is_none());
}

#[test]
fn studio_embeddings_keep_the_explicit_key_and_prefer_the_settings_base() {
    let environment = BTreeMap::from([
        (String::from("GOOGLE_API_KEY"), String::from("google-key")),
        (
            String::from("GEMINI_API_BASE"),
            String::from("https://env.example"),
        ),
    ]);
    let (executor, mut inputs) = gemini_embedding(
        &environment,
        Some("  api_base: https://settings.example\n"),
        "      api_key: deployed-key\n",
    );
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("deployed-key")
    );
    assert_eq!(inputs.api_base, "https://settings.example");
}
