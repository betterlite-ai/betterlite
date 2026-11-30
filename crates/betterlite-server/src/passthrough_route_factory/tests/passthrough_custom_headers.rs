use axum::http::StatusCode;

use super::super::ports::AdapterAnswer;
use super::support;

#[tokio::test]
async fn the_adapter_body_and_content_type_are_returned() {
    let scripted = support::scripted();
    scripted.state().answer = AdapterAnswer {
        body: support::json(r#"{"choices": []}"#),
        hidden_params: None,
    };
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let response = support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        support::header_text(&response, "content-type"),
        "application/json"
    );
    assert_eq!(
        support::json_body(response).await,
        support::json(r#"{"choices": []}"#)
    );
}

#[tokio::test]
async fn the_custom_headers_are_added_to_the_response() {
    let scripted = support::scripted();
    scripted.state().headers = support::headers(&[("x-custom", "yes"), ("x-other", "two")]);
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let response = support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(support::header_text(&response, "x-custom"), "yes");
    assert_eq!(support::header_text(&response, "x-other"), "two");
    assert_eq!(
        support::header_text(&response, "content-type"),
        "application/json"
    );
}

#[tokio::test]
async fn a_custom_content_type_replaces_the_json_one() {
    let scripted = support::scripted();
    scripted.state().headers = support::headers(&[("content-type", "text/plain")]);
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let response = support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        support::header_text(&response, "content-type"),
        "text/plain"
    );
}

#[tokio::test]
async fn the_success_status_is_recorded_for_the_call_id() {
    let scripted = support::scripted();
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        scripted.state().statuses,
        vec![("call-1".to_owned(), "success".to_owned())]
    );
}
