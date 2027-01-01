#![cfg(test)]

mod cases;
mod http_dispatch;
mod resolution;
mod safety;
pub(super) mod support;

use std::sync::Arc;

use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::request::EmbeddingRow;
use betterlite_prompts::arguments::json::Json;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;

use super::call::AdapterComposition;
use super::{Azure, embedding::prepare_with_deployment};
use crate::openai_dispatch::headers::merged_request;
use crate::operation::embedding::checked_request;
use crate::operation::{EmbeddingOperation, OperationError, OperationRequest};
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

fn row_options() -> EmbeddingRow {
    EmbeddingRow {
        passthrough: IndexMap::new(),
        allowed_openai_params: None,
        default_headers: Some(support::headers(&[
            ("x-default", "default"),
            ("x-row", "default"),
        ])),
        dimensions: None,
        encoding_format: None,
        user: None,
        headers: Some(support::headers(&[("x-row", "base")])),
        extra_headers: Some(support::headers(&[
            ("x-deployment", "1"),
            ("x-api-key", "row-secret"),
        ])),
        api_version: Some(String::from("2024-02-01")),
        max_retries: Some(2),
        extra_body: None,
        azure_ad_token: Some(SecretString::from("deployment-token")),
    }
}

// the server's order: the row under the call, the parameter check, then the live prepare with the token and header maps beside the request
async fn deployed_embedding(body: &str, row: EmbeddingRow) -> (PreparedChat, String) {
    let adapter = Azure {
        composition: AdapterComposition(Arc::new(support::composition(&[]))),
    };
    let deployment = token_only_deployment();
    let given: EmbeddingRequest = serde_json::from_str(body).expect("an embedding request");
    let (merged, transport) = merged_request(&given, row).expect("the row merges");
    let checked = checked_request(&merged, "azure", &deployment).expect("the params pass");
    let printed = format!("{merged:?} {checked:?}");
    let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("embed-up"),
        request: checked,
    }));
    let operation = format!("{request:?}");
    let prepared = prepare_with_deployment(&adapter, &request, &deployment, transport).await;
    let Ok(PreparedRequest::Embedding(embedding)) = prepared else {
        panic!("the embedding prepares");
    };
    (*embedding, format!("{printed} {operation}"))
}

fn sent_header<'chat>(chat: &'chat PreparedChat, name: &str) -> Option<&'chat str> {
    let value = chat.http.headers.get(name)?;
    value.to_str().ok()
}

#[tokio::test]
async fn a_token_only_deployment_sends_its_token_version_and_both_header_maps() {
    let body = r#"{"input":"a","default_headers":{"authorization":"Bearer hidden-token"}}"#;
    let (chat, printed) = deployed_embedding(body, row_options()).await;
    assert_eq!(
        chat.http.url.as_str(),
        "https://azure.test/openai/deployments/embed-up/embeddings?api-version=2024-02-01"
    );
    assert_eq!(
        sent_header(&chat, "authorization"),
        Some("Bearer deployment-token")
    );
    assert_eq!(sent_header(&chat, "api-key"), None);
    assert_eq!(sent_header(&chat, "x-row"), Some("base"));
    assert_eq!(sent_header(&chat, "x-deployment"), Some("1"));
    assert_eq!(sent_header(&chat, "x-api-key"), Some("row-secret"));
    assert_eq!(sent_header(&chat, "x-default"), Some("default"));
    assert!(!printed.contains("hidden-token"), "{printed}");
    let sent = support::parse(&chat.http.body);
    assert_eq!(support::at(&sent, "default_headers"), None);
    assert_eq!(support::at(&sent, "extra_headers"), None);
    assert_eq!(support::at(&sent, "headers"), None);
    assert_eq!(support::at(&sent, "azure_ad_token"), None);
    assert_eq!(support::at(&sent, "max_retries"), None);
    let debug = format!("{chat:?}");
    assert!(!debug.contains("deployment-token"), "{debug}");
    assert!(!debug.contains("row-secret"), "{debug}");
    assert!(!printed.contains("deployment-token"), "{printed}");
    assert!(!printed.contains("row-secret"), "{printed}");
    assert!(!printed.contains("x-row"), "{printed}");
}

// the router spreads the deployment's litellm_params first, so each argument the call sent replaces the deployment's
#[tokio::test]
async fn the_calls_own_version_token_and_extra_headers_replace_the_deployments() {
    let body = r#"{"input":"a","api_version":"2025-01-01","azure_ad_token":"call-token","extra_headers":{"x-call":"2","x-api-key":"caller-secret"}}"#;
    let (chat, printed) = deployed_embedding(body, row_options()).await;
    assert_eq!(chat.http.url.query(), Some("api-version=2025-01-01"));
    assert_eq!(
        sent_header(&chat, "authorization"),
        Some("Bearer call-token")
    );
    assert_eq!(sent_header(&chat, "x-call"), Some("2"));
    assert_eq!(sent_header(&chat, "x-row"), Some("base"));
    assert_eq!(sent_header(&chat, "x-deployment"), None);
    assert_eq!(sent_header(&chat, "x-api-key"), Some("caller-secret"));
    let debug = format!("{chat:?}");
    assert!(!debug.contains("call-token"), "{debug}");
    assert!(!debug.contains("caller-secret"), "{debug}");
    assert!(!printed.contains("call-token"), "{printed}");
    assert!(!printed.contains("caller-secret"), "{printed}");
    let sent = support::parse(&chat.http.body);
    assert_eq!(support::at(&sent, "azure_ad_token"), None);
}

#[tokio::test]
async fn a_deployment_without_options_keeps_the_default_version_and_no_token() {
    let (chat, _) = deployed_embedding(r#"{"input":"a"}"#, EmbeddingRow::default()).await;
    assert_eq!(
        chat.http.url.query(),
        Some("api-version=2025-02-01-preview")
    );
    assert_eq!(sent_header(&chat, "authorization"), None);
    assert_eq!(sent_header(&chat, "x-deployment"), None);
}

#[rstest]
#[case::unmodified(r#"{"input":"a"}"#, "binary")]
#[case::drop(
    r#"{"input":"a","additional_drop_params":["encoding_format"]}"#,
    "base64"
)]
#[tokio::test]
async fn azure_receives_the_row_format_unless_dropped(#[case] body: &str, #[case] expected: &str) {
    let mut row = row_options();
    row.encoding_format = Some(String::from("binary"));
    let (chat, _) = deployed_embedding(body, row).await;
    let sent = support::parse(&chat.http.body);
    assert_eq!(support::text_at(&sent, "encoding_format"), Some(expected));
}

// get_optional_params_embeddings takes model out of extra_body, and the SDK merges the rest into the JSON
#[tokio::test]
async fn an_extra_body_reaches_the_body_without_its_model() {
    let body = r#"{"input":"a","extra_body":{"model":"other","custom":{"nested":1}}}"#;
    let (chat, _) = deployed_embedding(body, EmbeddingRow::default()).await;
    let sent = support::parse(&chat.http.body);
    let custom = support::at(&sent, "custom").expect("the custom field");
    assert_eq!(
        support::at(custom, "nested"),
        Some(&Json::Number(Number::from(1_u8)))
    );
    assert_ne!(support::text_at(&sent, "model"), Some("other"));
    assert_eq!(support::at(&sent, "extra_body"), None);
}

// the SDK merges extra_body into the JSON only, so it can neither move the destination nor lose to a typed field
#[tokio::test]
async fn an_extra_body_wins_over_typed_fields_and_cannot_move_the_destination() {
    let body = r#"{"input":"a","dimensions":4,"user":"call","extra_body":{"api_base":"https://elsewhere.test","dimensions":8,"user":"extra"}}"#;
    let (chat, _) = deployed_embedding(body, row_options()).await;
    assert_eq!(chat.http.url.host_str(), Some("azure.test"));
    assert_eq!(
        sent_header(&chat, "authorization"),
        Some("Bearer deployment-token")
    );
    let sent = support::parse(&chat.http.body);
    assert_eq!(
        support::at(&sent, "dimensions"),
        Some(&Json::Number(Number::from(8_u8)))
    );
    assert_eq!(support::text_at(&sent, "user"), Some("extra"));
}

#[rstest]
#[case::count(1025, 1)]
#[case::bytes(1, 0xF001)]
fn header_maps_over_the_chat_caps_are_refused(#[case] count: usize, #[case] width: usize) {
    let value = "v".repeat(width);
    let entries: Vec<String> = (0..count)
        .map(|index| format!(r#""x-{index}":"{value}""#))
        .collect();
    let body = format!(
        r#"{{"input":"a","extra_headers":{{{}}}}}"#,
        entries.join(",")
    );
    let given: EmbeddingRequest = serde_json::from_str(&body).expect("an embedding request");
    let Err(refused) = merged_request(&given, EmbeddingRow::default()) else {
        panic!("a header map over the caps is refused");
    };
    assert!(matches!(refused, OperationError::Parameters { .. }));
}

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    let model = "gpt-http-upstream";
    let request = fixture::chat(model);
    let target = http_dispatch::deployment("https://deployment.test");
    let PreparedRequest::Chat(sent) = fixture::prepare("azure", target, &request).await else {
        panic!("expected chat")
    };
    fixture::wire(&sent.http.headers, &sent.http.body);
}
