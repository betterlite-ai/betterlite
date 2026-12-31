#![cfg(test)]

use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use rstest::rstest;
use secrecy::SecretString;
use tokio::runtime::Builder;

use super::configs::{provider_configs, request, runtime};
use super::subscription::subscriptions;
use crate::api::resource_sdk_settings::live_chains::fixtures::{
    answer, environment_only, managed, reads, recording,
};
use crate::api::responses_create::deps::CreateConfigFactory as _;
use crate::api::responses_create_http::config::{CreateConfig as _, CreateParams, Headers, Params};
use crate::api::vector_store_http_write::error::BaseLlmException;

const KEY: &str = "OPENAI_API_KEY";
const BASE_URL: &str = "OPENAI_BASE_URL";
const API_BASE: &str = "OPENAI_API_BASE";

#[tokio::test]
async fn live_openai_key_tracks_manager_changes_over_the_map() {
    let reader = recording(&[(KEY, "first"), (BASE_URL, "https://ignored.test")]);
    let secrets = managed(
        &reader,
        &[KEY],
        &[(KEY, "local"), (BASE_URL, "https://local.test/v1")],
    );
    let subscription = runtime();
    let provider = provider_configs(&secrets, &subscription)
        .create_config(&request("openai"))
        .unwrap();
    let params = CreateParams::default();
    let first = provider
        .validate_environment(Headers::new(), "model", &params)
        .await
        .unwrap();
    assert_eq!(first["Authorization"], "Bearer first");
    assert_eq!(first["Content-Type"], "application/json");
    assert_eq!(
        provider.complete_url(&params).await.unwrap(),
        "https://local.test/v1/responses"
    );
    answer(&reader, KEY, "second");
    let mut caller = first;
    caller.insert("Content-Type".to_owned(), "custom".to_owned());
    let second = provider
        .validate_environment(caller, "model", &params)
        .await
        .unwrap();
    assert_eq!(second["Authorization"], "Bearer second");
    assert_eq!(second["Content-Type"], "custom");
    assert_eq!(reads(&reader), [KEY, KEY]);
}

#[tokio::test]
async fn live_openai_falls_back_to_the_current_map_in_order() {
    let reader = recording(&[]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let subscription = runtime();
    let provider = provider_configs(&secrets, &subscription)
        .create_config(&request("openai"))
        .unwrap();
    let params = CreateParams::default();
    let headers = provider
        .validate_environment(Headers::new(), "model", &params)
        .await
        .unwrap();
    assert_eq!(headers["Authorization"], "Bearer None");
    assert_eq!(reads(&reader), [KEY]);
    secrets.environment.lock().await.insert(
        API_BASE.to_owned(),
        "https://fallback.test/v1///".to_owned(),
    );
    assert_eq!(
        provider.complete_url(&params).await.unwrap(),
        "https://fallback.test/v1/responses"
    );
    assert_eq!(reads(&reader), [KEY, BASE_URL, API_BASE]);
}

#[rstest]
#[case::openai("openai", KEY, BASE_URL)]
#[case::hosted_vllm("hosted_vllm", "HOSTED_VLLM_API_KEY", "HOSTED_VLLM_API_BASE")]
#[case::prism("prism", "PRISM_API_KEY", "PRISM_API_BASE")]
#[case::tensormesh(
    "tensormesh",
    "TENSORMESH_INFERENCE_API_KEY",
    "TENSORMESH_SERVERLESS_BASE_URL"
)]
#[tokio::test]
async fn live_empty_call_values_read_only_the_provider_names(
    #[case] slug: &str,
    #[case] key: &str,
    #[case] base: &str,
) {
    let reader = recording(&[(key, "managed"), (base, "https://vault.test/v1/")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let subscription = runtime();
    let provider = provider_configs(&secrets, &subscription)
        .create_config(&request(slug))
        .unwrap();
    let params = CreateParams {
        api_base: Some(String::new()),
        api_key: Some(SecretString::from("")),
        ssl_verify: None,
        extra: Params::new(),
    };
    let caller = Headers::from([("Authorization".to_owned(), "old".to_owned())]);
    let headers = provider
        .validate_environment(caller, "model", &params)
        .await
        .unwrap();
    assert_eq!(headers["Authorization"], "Bearer managed");
    assert_eq!(reads(&reader), [key]);
    assert_eq!(
        provider.complete_url(&params).await.unwrap(),
        "https://vault.test/v1/responses"
    );
    assert_eq!(reads(&reader), [key, base]);
}

#[rstest]
#[case::openai("openai")]
#[case::hosted_vllm("hosted_vllm")]
#[case::prism("prism")]
#[tokio::test]
async fn live_call_key_and_base_skip_their_reads(#[case] slug: &str) {
    let reader = recording(&[]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let subscription = runtime();
    let provider = provider_configs(&secrets, &subscription)
        .create_config(&request(slug))
        .unwrap();
    let mut params = CreateParams {
        api_key: Some(SecretString::from("explicit")),
        api_base: None,
        ssl_verify: None,
        extra: Params::new(),
    };
    let headers = provider
        .validate_environment(Headers::new(), "model", &params)
        .await
        .unwrap();
    assert_eq!(headers["Authorization"], "Bearer explicit");
    params.api_key = None;
    params.api_base = Some("https://call.test/v1/".to_owned());
    assert_eq!(
        provider.complete_url(&params).await.unwrap(),
        "https://call.test/v1/responses"
    );
    assert!(reads(&reader).is_empty());
}

#[tokio::test]
async fn live_hosted_vllm_uses_placeholder_and_requires_a_base() {
    let reader = recording(&[]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let subscription = runtime();
    let provider = provider_configs(&secrets, &subscription)
        .create_config(&request("hosted_vllm"))
        .unwrap();
    let params = CreateParams::default();
    let headers = provider
        .validate_environment(Headers::new(), "model", &params)
        .await
        .unwrap();
    assert_eq!(headers["Authorization"], "Bearer fake-api-key");
    assert_eq!(reads(&reader), ["HOSTED_VLLM_API_KEY"]);
    let missing = provider.complete_url(&params).await.unwrap_err();
    assert!(missing.to_string().contains("HOSTED_VLLM_API_BASE"));
    answer(&reader, "HOSTED_VLLM_API_BASE", "https://hosted.test");
    assert_eq!(
        provider.complete_url(&params).await.unwrap(),
        "https://hosted.test/v1/responses"
    );
    assert_eq!(
        reads(&reader),
        [
            "HOSTED_VLLM_API_KEY",
            "HOSTED_VLLM_API_BASE",
            "HOSTED_VLLM_API_BASE"
        ]
    );
}

#[tokio::test]
async fn live_prism_keeps_headers_and_uses_the_descriptor_default() {
    let reader = recording(&[("PRISM_API_KEY", ""), ("PRISM_API_BASE", "")]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let subscription = runtime();
    let provider = provider_configs(&secrets, &subscription)
        .create_config(&request("prism"))
        .unwrap();
    let params = CreateParams::default();
    let caller = Headers::from([("Authorization".to_owned(), "custom".to_owned())]);
    let headers = provider
        .validate_environment(caller.clone(), "model", &params)
        .await
        .unwrap();
    assert_eq!(headers, caller);
    assert_eq!(
        provider.complete_url(&params).await.unwrap(),
        "https://api.prisminference.com/v1/responses"
    );
    assert_eq!(reads(&reader), ["PRISM_API_KEY", "PRISM_API_BASE"]);
}

#[rstest]
#[case::xai("xai")]
#[case::chatgpt("chatgpt")]
#[case::copilot("github_copilot")]
#[tokio::test]
async fn live_subscription_configs_do_not_read_names(#[case] slug: &str) {
    let reader = recording(&[]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let fixture = subscriptions();
    let provider = provider_configs(&secrets, &fixture.runtime)
        .create_config(&request(slug))
        .unwrap();
    let params = CreateParams::default();
    let result = provider
        .validate_environment(Headers::new(), "gpt-5", &params)
        .await;
    if slug == "xai" {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("XAI API key is required")
        );
    } else {
        assert!(result.unwrap().contains_key("Authorization"));
    }
    assert!(
        provider
            .complete_url(&params)
            .await
            .unwrap()
            .ends_with("/responses")
    );
    assert!(reads(&reader).is_empty());
}

#[rstest]
#[case::openai("openai", KEY, BASE_URL)]
#[case::hosted_vllm("hosted_vllm", "HOSTED_VLLM_API_KEY", "HOSTED_VLLM_API_BASE")]
#[case::prism("prism", "PRISM_API_KEY", "PRISM_API_BASE")]
fn live_lookup_failure_names_the_variable_and_returns_500(
    #[case] slug: &str,
    #[case] key: &str,
    #[case] base: &str,
) {
    let secrets = environment_only(&[(key, "private"), (base, "https://private.test")]);
    let subscription = runtime();
    let provider = provider_configs(&secrets, &subscription)
        .create_config(&request(slug))
        .unwrap();
    let params = CreateParams::default();
    // A stopped runtime cancels the lookup task before it can read the map.
    let executor = Builder::new_current_thread().build().unwrap();
    let handle = executor.handle().clone();
    drop(executor);
    let validation = provider.validate_environment(Headers::new(), "model", &params);
    let failed = handle.block_on(validation).unwrap_err();
    let error = failed.source.downcast_ref::<BaseLlmException>().unwrap();
    assert_eq!(error.status_code, 500);
    assert!(error.message.contains(key));
    assert!(error.message.contains("the secret lookup task failed"));
    assert!(!error.message.contains("private"));
    let missing = handle.block_on(provider.complete_url(&params)).unwrap_err();
    let url_error = missing.source.downcast_ref::<BaseLlmException>().unwrap();
    assert_eq!(url_error.status_code, 500);
    assert!(url_error.message.contains(base));
    assert!(url_error.message.contains("the secret lookup task failed"));
    assert!(!url_error.message.contains("private"));
}
