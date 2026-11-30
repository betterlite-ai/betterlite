use axum::http::StatusCode;

use super::super::ports::AdapterRoute;
use super::support;

#[tokio::test]
async fn parses_the_body_and_resolves_the_call_id_from_the_header() {
    let scripted = support::scripted();
    let (endpoint, adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4", "messages": []}"#);
    let response = support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let state = scripted.state();
    let (route, data) = &state.adapter_called[0];
    assert_eq!(*route, AdapterRoute::Router);
    assert_eq!(data["litellm_call_id"].as_str(), Some("call-1"));
    assert_eq!(data["adapter_id"].as_str(), Some(adapter_id.as_str()));
    assert_eq!(data["model"].as_str(), Some("gpt-4"));
    assert!(data["messages"].is_array());
}

#[tokio::test]
async fn an_oversized_call_id_header_is_replaced() {
    let scripted = support::scripted();
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let long = "x".repeat(257);
    let mut request = support::request_with(
        "POST",
        "/v1/chat/completions",
        &[("x-litellm-call-id", long.as_str())],
        r#"{"model": "gpt-4"}"#,
    );
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let call_id = support::first_adapter_data(&scripted)["litellm_call_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(call_id, long);
    assert_eq!(call_id.len(), 36);
}

#[tokio::test]
async fn a_body_that_is_not_json_is_refused() {
    let scripted = support::scripted();
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request("not json");
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.code, "400");
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(
        error.headers.get("x-litellm-call-id").map(String::as_str),
        Some("call-1")
    );
    assert_eq!(scripted.state().failed.len(), 1);
}

#[tokio::test]
async fn a_body_that_is_not_a_json_object_is_refused() {
    let scripted = support::scripted();
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request("[1, 2]");
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.code, "400");
    assert_eq!(error.message, "the request body must be a JSON object");
}
