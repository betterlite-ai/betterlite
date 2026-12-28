#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::sections::resource_sdk_settings;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::{Fixture, azure_call, bare_settings, create_body, failure, input, raw, redactor};
use crate::api::assistant_records::ClientClass;

#[rstest]
#[case::openai_client(ClientClass::OpenAi, None)]
#[case::azure_openai_client(ClientClass::AzureOpenAi, None)]
#[case::async_openai_client(ClientClass::AsyncOpenAi, Some(ClientClass::AsyncOpenAi))]
#[case::async_azure_client(ClientClass::AsyncAzureOpenAi, Some(ClientClass::AsyncAzureOpenAi))]
#[tokio::test]
async fn assistant_create_azure_options(
    #[case] client: ClientClass,
    #[case] expected: Option<ClientClass>,
) {
    let redactor = redactor();
    let fixture = Fixture::new(bare_settings())
        .env("AZURE_API_BASE", "https://azure.test")
        .env("AZURE_API_VERSION", "2024-02-15-preview")
        .env("AZURE_API_KEY", "key-settings");
    let resolution = fixture.resolution();
    let service = fixture.service(&resolution, &redactor);
    let mut request = input(raw(r#"{"provider": "azure"}"#));
    request.client = Some(client);
    let result = service.create_assistants(&request).await.expect("answered");
    assert_eq!(azure_call(&result).client, expected);
}

#[tokio::test]
async fn assistant_create_azure_request_values() {
    let redactor = redactor();
    let fixture = Fixture::new(bare_settings())
        .env("AZURE_API_BASE", "https://azure.test")
        .env("AZURE_API_VERSION", "2024-02-15-preview")
        .env("AZURE_API_KEY", "key-settings");
    let resolution = fixture.resolution();
    let service = fixture.service(&resolution, &redactor);

    // the request's api_version wins over the configured one, and a numeric timeout bounds the call
    let request = input(raw(r#"{
        "provider": "azure",
        "api_version": "2020-01-01",
        "timeout": 7.5
    }"#));
    let result = service.create_assistants(&request).await.expect("answered");
    let call = azure_call(&result);
    assert_eq!(call.api_version.as_deref(), Some("2020-01-01"));
    assert_eq!(call.litellm_params.timeout, Some(7.5_f64));
    let seen = fixture.transport.seen();
    assert_eq!(
        seen[0].url,
        "https://azure.test/openai/assistants?api-version=2020-01-01"
    );
    assert_eq!(seen[0].deadline, Duration::from_millis(7500));

    // a structured timeout is accepted for azure and leaves the deadline at the SDK default
    let phases_request = input(raw(r#"{"provider": "azure", "timeout": {"read": 9.0}}"#));
    let phases_result = service
        .create_assistants(&phases_request)
        .await
        .expect("answered");
    assert_eq!(azure_call(&phases_result).litellm_params.timeout, None);
    assert_eq!(
        fixture.transport.seen()[1].deadline,
        Duration::from_secs(600)
    );

    // an azure call with no base anywhere has no default and fails as a bare ValueError
    let fixture_unset = Fixture::new(resource_sdk_settings::Settings::default());
    let unset_resolution = fixture_unset.resolution();
    let unset_service = fixture_unset.service(&unset_resolution, &redactor);
    let unset_request = input(raw(r#"{"provider": "azure", "api_key": "sk-azure"}"#));
    let missing = failure(unset_service.create_assistants(&unset_request).await);
    assert_eq!(missing.class, "ValueError");
    assert_eq!(missing.status, None);
}

#[rstest]
#[case::absent(false)]
#[case::empty(true)]
#[tokio::test]
async fn assistant_create_azure_token(#[case] empty_extra_body: bool) {
    let redactor = redactor();
    let fixture = Fixture::new(bare_settings())
        .env("AZURE_API_BASE", "https://azure.test")
        .env("AZURE_API_VERSION", "2024-02-15-preview")
        .env("AZURE_OPENAI_API_KEY", "key-settings")
        .env("AZURE_AD_TOKEN", "token-env");
    let resolution = fixture.resolution();
    let service = fixture.service(&resolution, &redactor);

    // an explicit null extra_body reads the environment token, which the facade drops
    let request = input(raw(r#"{"provider": "azure", "extra_body": null}"#));
    let result = service
        .acreate_assistants(&request)
        .await
        .expect("answered");
    let call = azure_call(&result);
    assert_eq!(
        call.azure_ad_token
            .as_ref()
            .map(SecretString::expose_secret),
        Some("token-env")
    );
    assert_eq!(call.api_base.as_deref(), Some("https://azure.test"));
    assert_eq!(call.api_version.as_deref(), Some("2024-02-15-preview"));
    let seen = fixture.transport.seen();
    assert_eq!(
        seen[0].url,
        "https://azure.test/openai/assistants?api-version=2024-02-15-preview"
    );
    assert_eq!(seen[0].headers["api-key"], "key-settings");
    assert!(!seen[0].headers.contains_key("authorization"));

    // an absent or empty extra_body reads no environment token
    let mut plain_request = input(raw(r#"{"provider": "azure"}"#));
    if empty_extra_body {
        plain_request.extra_body = Some(Some(BTreeMap::new()));
    }
    let plain_result = service
        .create_assistants(&plain_request)
        .await
        .expect("answered");
    assert!(azure_call(&plain_result).azure_ad_token.is_none());

    // a body token wins and is popped; every other extra_body key stays out of the request
    let body_request = input(raw(r#"{
        "provider": "azure",
        "azure_ad_token": "token-params",
        "extra_body": {"azure_ad_token": "token-body", "other": "x"}
    }"#));
    let body_result = service
        .acreate_assistants(&body_request)
        .await
        .expect("answered");
    let body_call = azure_call(&body_result);
    assert_eq!(
        body_call
            .azure_ad_token
            .as_ref()
            .map(SecretString::expose_secret),
        Some("token-body")
    );
    assert_eq!(
        body_call
            .litellm_params
            .azure_ad_token
            .as_ref()
            .map(SecretString::expose_secret),
        Some("token-params")
    );
    assert_eq!(
        fixture.transport.seen()[2].body,
        create_body(raw(r#"{"model": "gpt-4o-mini"}"#))
    );

    // the litellm_params token reaches the SDK and the facade's own token never does
    let fixture_bearer = Fixture::new(bare_settings()).env("AZURE_API_BASE", "https://azure.test");
    let bearer_resolution = fixture_bearer.resolution();
    let bearer_service = fixture_bearer.service(&bearer_resolution, &redactor);
    let params_request = input(raw(
        r#"{"provider": "azure", "azure_ad_token": "token-params"}"#,
    ));
    bearer_service
        .create_assistants(&params_request)
        .await
        .expect("answered");
    let bearer_seen = fixture_bearer.transport.seen();
    assert_eq!(
        bearer_seen[0].headers["authorization"],
        "Bearer token-params"
    );
    assert!(!bearer_seen[0].headers.contains_key("api-key"));
}
