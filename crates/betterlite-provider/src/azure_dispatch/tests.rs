#![cfg(test)]

mod cases;
mod http_dispatch;
mod resolution;
mod safety;
pub(super) mod support;

use std::sync::Arc;

use betterlite_models::controls::json_value::JsonValue;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;

use super::call::AdapterComposition;
use super::{Azure, DeploymentOptions, prepare_with_deployment};
use crate::operation::{EmbeddingOperation, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedRequest};

#[derive(Clone, Copy)]
enum Family {
    Chat,
    Embedding,
    Text,
    OpenAiRegression,
    MissingBase,
    ConfigRanks,
    OSeries,
    Http,
    HeaderRetryMerge,
}

// One row per azure provider oracle case file, each driving the production composition.
#[rstest]
#[case::azure_chat_dispatch(Family::Chat)]
#[case::azure_embedding_dispatch(Family::Embedding)]
#[case::azure_text_dispatch(Family::Text)]
#[case::azure_openai_regression(Family::OpenAiRegression)]
#[case::azure_missing_base(Family::MissingBase)]
#[case::azure_config_ranks(Family::ConfigRanks)]
#[case::azure_o_series_dispatch(Family::OSeries)]
#[case::azure_provider_dispatch_http(Family::Http)]
#[case::azure_header_retry_merge(Family::HeaderRetryMerge)]
#[tokio::test]
async fn azure_dispatch_cases(#[case] family: Family) {
    match family {
        Family::Chat => cases::chat_dispatch(),
        Family::Embedding => cases::embedding_dispatch(),
        Family::Text => cases::text_dispatch(),
        Family::OpenAiRegression => cases::openai_regression(),
        Family::MissingBase => resolution::missing_base(),
        Family::ConfigRanks => resolution::config_ranks(),
        Family::OSeries => cases::o_series_dispatch(),
        Family::Http => http_dispatch::check_all().await,
        Family::HeaderRetryMerge => resolution::header_retry_merge(),
    }
}

// a deployment with a base and no key, so only a token can authenticate it
fn token_only_deployment() -> Deployment {
    let mut params = IndexMap::new();
    params.insert(
        String::from("model"),
        JsonValue::Text(String::from("embed-up")),
    );
    params.insert(
        String::from("api_base"),
        JsonValue::Text(String::from("https://azure.test")),
    );
    Deployment::from_params(params).expect("the deployment")
}

fn row_options() -> DeploymentOptions {
    DeploymentOptions {
        api_version: Some(String::from("2024-02-01")),
        azure_ad_token: Some(SecretString::from("deployment-token")),
        extra_headers: Some(support::headers(&[("x-deployment", "1")])),
    }
}

async fn deployed_embedding(body: &str, options: DeploymentOptions) -> PreparedChat {
    let adapter = Azure {
        composition: AdapterComposition(Arc::new(support::composition(&[]))),
    };
    let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("embed-up"),
        request: serde_json::from_str(body).expect("an embedding request"),
    }));
    let deployment = token_only_deployment();
    let prepared = prepare_with_deployment(&adapter, &request, &deployment, options).await;
    let Ok(PreparedRequest::Embedding(embedding)) = prepared else {
        panic!("the embedding prepares");
    };
    *embedding
}

fn sent_header<'chat>(chat: &'chat PreparedChat, name: &str) -> Option<&'chat str> {
    chat.http
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
}

#[tokio::test]
async fn a_token_only_deployment_sends_its_token_version_and_extra_headers() {
    let chat = deployed_embedding(
        r#"{"input":"a","default_headers":{"x-default":"1"}}"#,
        row_options(),
    )
    .await;
    assert_eq!(
        chat.http.url.as_str(),
        "https://azure.test/openai/deployments/embed-up/embeddings?api-version=2024-02-01"
    );
    assert_eq!(
        sent_header(&chat, "authorization"),
        Some("Bearer deployment-token")
    );
    assert_eq!(sent_header(&chat, "api-key"), None);
    assert_eq!(sent_header(&chat, "x-deployment"), Some("1"));
    assert_eq!(sent_header(&chat, "x-default"), None);
    let body = support::parse(&chat.http.body);
    assert_eq!(support::at(&body, "default_headers"), None);
    assert_eq!(support::at(&body, "extra_headers"), None);
    assert!(!format!("{chat:?}").contains("deployment-token"));
}

// the router spreads the deployment's litellm_params first, so each argument the call sent replaces the deployment's
#[tokio::test]
async fn the_calls_own_version_token_and_extra_headers_replace_the_deployments() {
    let body = r#"{"input":"a","api_version":"2025-01-01","azure_ad_token":"call-token","extra_headers":{"x-call":"2"}}"#;
    let chat = deployed_embedding(body, row_options()).await;
    assert_eq!(chat.http.url.query(), Some("api-version=2025-01-01"));
    assert_eq!(
        sent_header(&chat, "authorization"),
        Some("Bearer call-token")
    );
    assert_eq!(sent_header(&chat, "x-call"), Some("2"));
    assert_eq!(sent_header(&chat, "x-deployment"), None);
    assert!(!format!("{chat:?}").contains("call-token"));
}

#[tokio::test]
async fn a_deployment_without_options_keeps_the_default_version_and_no_token() {
    let chat = deployed_embedding(r#"{"input":"a"}"#, DeploymentOptions::default()).await;
    assert_eq!(
        chat.http.url.query(),
        Some("api-version=2025-02-01-preview")
    );
    assert_eq!(sent_header(&chat, "authorization"), None);
    assert_eq!(sent_header(&chat, "x-deployment"), None);
}
