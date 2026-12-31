#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_provider::openai_dispatch::OpenAi;
use betterlite_provider::operation::OperationRequest;
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::ExposeSecret;
use serde::de::IgnoredAny;

use crate::server::chat_setup::chat_executor;

use super::{CallError, embedding_operation, studio_embedding_settings};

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

const OPENAI_EMBEDDING: &str =
    "model_list:\n  - model_name: e\n    litellm_params:\n      api_key: sk-test\n";

fn openai_embedding(litellm_settings: &str, params: &str) -> (ChatExecutor, Deployment) {
    let environment = BTreeMap::new();
    let source = format!("{litellm_settings}{OPENAI_EMBEDDING}{params}");
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(3)).unwrap();
    let inputs = Deployment::from_chat(&executor.deployments[0]);
    (executor, inputs)
}

fn operation(
    executor: &ChatExecutor,
    inputs: &Deployment,
    body: &str,
) -> Result<OperationRequest, CallError<EmbeddingError>> {
    let request: EmbeddingRequest = serde_json::from_str(body).unwrap();
    embedding_operation(&executor.deployments[0], inputs, &request)
}

fn sent(result: Result<OperationRequest, CallError<EmbeddingError>>) -> EmbeddingRequest {
    let Ok(OperationRequest::Embedding(operation)) = result else {
        panic!("the request passes the parameter check");
    };
    operation.request
}

const OLDER: &str = "      model: openai/text-embedding-ada-002\n";
const NEWER: &str = "      model: openai/text-embedding-3-small\n";

#[test]
fn an_older_openai_model_refuses_dimensions_before_any_provider_call() {
    let (executor, inputs) = openai_embedding("", OLDER);
    let refused = operation(&executor, &inputs, r#"{"input":"a","dimensions":8}"#);
    let Err(CallError::Route(EmbeddingError::Unsupported { name })) = refused else {
        panic!("dimensions is refused as a 400");
    };
    assert_eq!(name, "dimensions");
}

#[rstest]
#[case::global_flag(
    "litellm_settings:\n  drop_params: true\n",
    "",
    r#"{"input":"a","dimensions":8}"#
)]
#[case::deployment_flag("", "      drop_params: true\n", r#"{"input":"a","dimensions":8}"#)]
#[case::call_flag("", "", r#"{"input":"a","dimensions":8,"drop_params":true}"#)]
fn either_drop_flag_drops_dimensions_on_an_older_model(
    #[case] settings: &str,
    #[case] params: &str,
    #[case] body: &str,
) {
    let (executor, inputs) = openai_embedding(settings, &format!("{OLDER}{params}"));
    let request = sent(operation(&executor, &inputs, body));
    assert_eq!(request.dimensions, None);
    assert!(!request.passthrough.contains_key("drop_params"));
}

#[rstest]
#[case::allowed(
    OLDER,
    r#"{"input":"a","dimensions":8,"allowed_openai_params":["dimensions"]}"#
)]
#[case::newer_model(NEWER, r#"{"input":"a","dimensions":8}"#)]
fn dimensions_stay_when_allowed_or_supported(#[case] params: &str, #[case] body: &str) {
    let (executor, inputs) = openai_embedding("", params);
    let request = sent(operation(&executor, &inputs, body));
    assert_eq!(request.dimensions, Some(8));
}

#[test]
fn additional_drop_params_removes_user_and_keeps_dimensions() {
    let (executor, inputs) = openai_embedding("", NEWER);
    let body = r#"{"input":"a","dimensions":8,"user":"u1","additional_drop_params":["user"]}"#;
    let request = sent(operation(&executor, &inputs, body));
    assert_eq!(request.user, None);
    assert_eq!(request.dimensions, Some(8));
}

// the Studio adapter maps its own options, so the gateway hands it the request as the caller sent it
#[test]
fn a_provider_outside_the_check_gets_the_request_unchanged() {
    let (executor, inputs) = gemini_embedding(&BTreeMap::new(), None, "");
    let body = r#"{"input":"a","dimensions":8,"drop_params":true}"#;
    let request = sent(operation(&executor, &inputs, body));
    assert_eq!(request.dimensions, Some(8));
    assert!(request.passthrough.contains_key("drop_params"));
}

#[test]
fn the_openai_gateway_sends_the_merged_headers_and_keeps_the_maps_out_of_the_body() {
    let (executor, inputs) = openai_embedding("", NEWER);
    let body = r#"{"input":"a","headers":{"x-shared":"base","x-base":"1"},"extra_headers":{"x-shared":"extra"},"default_headers":{"x-default":"1"}}"#;
    let Ok(checked) = operation(&executor, &inputs, body) else {
        panic!("the request passes the parameter check");
    };
    let prepared = Provider::OpenAi(OpenAi)
        .prepare(&checked, &inputs, &executor.catalog)
        .unwrap();
    let PreparedRequest::Embedding(embedding) = prepared else {
        panic!("an embedding prepares the embedding request");
    };
    let headers = &embedding.http.headers;
    assert_eq!(headers.get("x-shared").unwrap(), "extra");
    assert_eq!(headers.get("x-base").unwrap(), "1");
    assert_eq!(headers.get("authorization").unwrap(), "Bearer sk-test");
    let sent_body: BTreeMap<String, IgnoredAny> =
        serde_json::from_slice(&embedding.http.body).unwrap();
    assert_eq!(
        sent_body.keys().map(String::as_str).collect::<Vec<_>>(),
        ["input", "model"]
    );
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
