#![cfg(test)]

use axum::body::{Bytes, to_bytes};
use axum::extract::RawQuery;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::{get_prompt, post_preview};

const CURRENT_MESSAGE_ONLY: &str = "Classify only the current message; use the other sections to \
    disambiguate its difficulty.";

#[derive(Deserialize)]
struct PromptBody {
    system_prompt: String,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Deserialize)]
struct ErrorDetail {
    #[serde(rename = "type")]
    kind: String,
    param: Option<String>,
    code: String,
}

#[derive(Deserialize)]
struct ValidationBody {
    detail: Vec<ValidationIssue>,
}

#[derive(Deserialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: String,
    loc: Vec<String>,
    msg: String,
}

async fn json_body<T>(response: Response) -> T
where
    T: DeserializeOwned,
{
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn get_answers_with_the_default_prompt() {
    let response = get_prompt(RawQuery(None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: PromptBody = json_body(response).await;
    assert!(body.system_prompt.starts_with(
        "Classify the complexity of a user request into exactly one tier.\n\nJudge the \
         intellectual difficulty of answering correctly, not how short the request is."
    ));
    assert!(
        body.system_prompt
            .contains("- SIMPLE: greetings, chitchat, or factual lookups")
    );
}

#[tokio::test]
async fn get_uses_the_context_window_query() {
    let response = get_prompt(RawQuery(Some("context_window_size=0".to_owned()))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: PromptBody = json_body(response).await;
    assert!(body.system_prompt.ends_with(CURRENT_MESSAGE_ONLY));
}

#[tokio::test]
async fn get_uses_the_tier_labels_query() {
    let raw = "tier_labels=%7B%22SIMPLE%22%3A%22Cheap%22%7D".to_owned();
    let response = get_prompt(RawQuery(Some(raw))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: PromptBody = json_body(response).await;
    assert!(
        body.system_prompt
            .contains("- Cheap: greetings, chitchat, or factual lookups")
    );
    assert!(!body.system_prompt.contains("- SIMPLE:"));
}

#[tokio::test]
async fn get_uses_the_classification_rubric_query() {
    let raw = "classification_rubric=business".to_owned();
    let response = get_prompt(RawQuery(Some(raw))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: PromptBody = json_body(response).await;
    assert!(
        body.system_prompt
            .contains("- SIMPLE: greetings, chitchat, or lookups of a fact, policy, price")
    );
}

#[tokio::test]
async fn get_keeps_the_last_repeated_window() {
    let raw = "context_window_size=abc&context_window_size=0".to_owned();
    let response = get_prompt(RawQuery(Some(raw))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: PromptBody = json_body(response).await;
    assert!(body.system_prompt.ends_with(CURRENT_MESSAGE_ONLY));
}

#[tokio::test]
async fn get_keeps_the_last_repeated_rubric() {
    let raw = "classification_rubric=poetic&classification_rubric=business".to_owned();
    let response = get_prompt(RawQuery(Some(raw))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: PromptBody = json_body(response).await;
    assert!(
        body.system_prompt
            .contains("- SIMPLE: greetings, chitchat, or lookups of a fact, policy, price")
    );
}

#[tokio::test]
async fn get_validates_the_last_repeated_window() {
    let raw = "context_window_size=0&context_window_size=abc".to_owned();
    let response = get_prompt(RawQuery(Some(raw))).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: ValidationBody = json_body(response).await;
    assert_eq!(body.detail[0].kind, "int_parsing");
}

#[tokio::test]
async fn get_rejects_an_unparsable_window() {
    let response = get_prompt(RawQuery(Some("context_window_size=abc".to_owned()))).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: ValidationBody = json_body(response).await;
    assert_eq!(body.detail[0].kind, "int_parsing");
    assert_eq!(
        body.detail[0].loc,
        vec!["query".to_owned(), "context_window_size".to_owned()]
    );
    assert_eq!(
        body.detail[0].msg,
        "Input should be a valid integer, unable to parse string as an integer"
    );
}

#[tokio::test]
async fn get_rejects_an_unknown_rubric() {
    let response = get_prompt(RawQuery(Some("classification_rubric=poetic".to_owned()))).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: ValidationBody = json_body(response).await;
    assert_eq!(body.detail[0].kind, "enum");
    assert_eq!(
        body.detail[0].loc,
        vec!["query".to_owned(), "classification_rubric".to_owned()]
    );
}

#[tokio::test]
async fn get_reports_a_negative_window_as_a_proxy_error() {
    let response = get_prompt(RawQuery(Some("context_window_size=-1".to_owned()))).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: ErrorBody = json_body(response).await;
    assert_eq!(body.error.kind, "bad_request_error");
    assert_eq!(body.error.param.as_deref(), Some("context_window_size"));
    assert_eq!(body.error.code, "400");
}

#[tokio::test]
async fn post_answers_with_the_body_window() {
    let response = post_preview(Bytes::from_static(br#"{"context_window_size": 0}"#)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: PromptBody = json_body(response).await;
    assert!(body.system_prompt.ends_with(CURRENT_MESSAGE_ONLY));
}

#[tokio::test]
async fn post_rejects_a_negative_window() {
    let response = post_preview(Bytes::from_static(br#"{"context_window_size": -1}"#)).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: ValidationBody = json_body(response).await;
    assert_eq!(body.detail[0].kind, "value_error");
    assert_eq!(
        body.detail[0].loc,
        vec!["body".to_owned(), "context_window_size".to_owned()]
    );
}

#[tokio::test]
async fn post_reports_a_label_failure_as_a_proxy_error() {
    let response = post_preview(Bytes::from_static(br#"{"tier_labels": {"SIMPLE": ""}}"#)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: ErrorBody = json_body(response).await;
    assert_eq!(body.error.kind, "bad_request_error");
    assert_eq!(body.error.param.as_deref(), Some("tier_labels"));
    assert_eq!(body.error.code, "400");
}
