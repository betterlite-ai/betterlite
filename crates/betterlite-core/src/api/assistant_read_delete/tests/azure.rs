#![cfg(test)]

use betterlite_prompts::arguments::json::Json;
use secrecy::SecretString;

use super::{DELETED, azure_values, delete_azure, empty_settings, exposed, facade, harness};
use crate::api::assistant_read_delete::AssistantReadDeleteResult;
use crate::api::assistant_read_delete::request::{
    AssistantReadDeleteInput, AssistantTimeout, AssistantWrapper, TimeoutPhases,
};
use crate::api::resource_sdk_settings::live_chains::fixtures::environment_only;

// an Azure call whose environment holds AZURE_AD_TOKEN, which only a null extra_body reads
async fn azure_call(input: &AssistantReadDeleteInput) -> AssistantReadDeleteResult {
    let (_, dispatch) = harness(200, DELETED);
    let mut service = facade(dispatch, empty_settings());
    service.secrets = environment_only(&[("AZURE_AD_TOKEN", "env-token")]);
    service.run(input).await.unwrap()
}

async fn kwargs_token_stays_in_litellm_params() {
    let mut input = delete_azure(AssistantWrapper::Sync);
    input.params.azure_ad_token = Some(SecretString::from("kwarg-token"));
    input.params.max_retries = Some(4);
    let result = azure_call(&input).await;
    let values = azure_values(&result);
    assert!(values.azure_ad_token.is_none());
    assert_eq!(
        exposed(values.params.azure_ad_token.as_ref()),
        Some("kwarg-token")
    );
    assert_eq!(values.params.max_retries, Some(4));
    assert_eq!(
        values.params.timeout, None,
        "an absent kwargs timeout stays absent"
    );
    assert!(values.extra_body.is_empty());
}

async fn a_number_timeout_reaches_litellm_params() {
    let mut input = delete_azure(AssistantWrapper::Sync);
    input.params.timeout = Some(AssistantTimeout::Number(9.5));
    let result = azure_call(&input).await;
    assert_eq!(azure_values(&result).params.timeout, Some(9.5_f64));
}

async fn a_text_timeout_reaches_litellm_params() {
    let mut input = delete_azure(AssistantWrapper::Sync);
    input.params.timeout = Some(AssistantTimeout::Text(" 7.5 ".to_owned()));
    let result = azure_call(&input).await;
    assert_eq!(azure_values(&result).params.timeout, Some(7.5_f64));
}

async fn a_structured_timeout_skips_litellm_params() {
    let mut input = delete_azure(AssistantWrapper::Sync);
    input.params.timeout = Some(AssistantTimeout::Structured(TimeoutPhases {
        connect: Some(1.0_f64),
        read: None,
        write: None,
        pool: None,
    }));
    let result = azure_call(&input).await;
    assert_eq!(
        azure_values(&result).params.timeout,
        None,
        "an httpx.Timeout leaves litellm_params without one"
    );
}

async fn a_null_extra_body_uses_the_env_token() {
    let mut input = delete_azure(AssistantWrapper::Sync);
    input.extra_body = Some(None);
    let result = azure_call(&input).await;
    let values = azure_values(&result);
    assert_eq!(exposed(values.azure_ad_token.as_ref()), Some("env-token"));
}

async fn the_body_token_wins_and_is_removed() {
    let body = indexmap::IndexMap::from([
        (
            "azure_ad_token".to_owned(),
            Json::Text("body-token".to_owned()),
        ),
        ("other".to_owned(), Json::Bool(true)),
    ]);
    let mut input = delete_azure(AssistantWrapper::Sync);
    input.extra_body = Some(Some(body));
    let result = azure_call(&input).await;
    let values = azure_values(&result);
    assert_eq!(exposed(values.azure_ad_token.as_ref()), Some("body-token"));
    assert!(!values.extra_body.contains_key("azure_ad_token"));
    assert_eq!(values.extra_body.get("other"), Some(&Json::Bool(true)));
}

async fn an_empty_extra_body_leaves_no_token() {
    let mut input = delete_azure(AssistantWrapper::Sync);
    input.extra_body = Some(Some(indexmap::IndexMap::new()));
    let result = azure_call(&input).await;
    assert!(azure_values(&result).azure_ad_token.is_none());
}

#[tokio::test]
async fn azure_extra_body_reads_and_removes_the_token() {
    kwargs_token_stays_in_litellm_params().await;
    a_number_timeout_reaches_litellm_params().await;
    a_text_timeout_reaches_litellm_params().await;
    a_structured_timeout_skips_litellm_params().await;
    a_null_extra_body_uses_the_env_token().await;
    the_body_token_wins_and_is_removed().await;
    an_empty_extra_body_leaves_no_token().await;
}
