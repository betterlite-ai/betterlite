use betterlite_config::sections::settings::JsonValue;

use super::support;

#[tokio::test]
async fn an_adapter_failure_calls_the_post_call_failure_hook() {
    let scripted = support::scripted();
    scripted.state().failure = Some(support::proxy_error(
        "503",
        "custom_error",
        "adapter exploded",
    ));
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.message, "adapter exploded");
    assert_eq!(error.error_type, "custom_error");
    assert_eq!(error.code, "503");
    assert_eq!(
        error.headers.get("x-litellm-call-id").map(String::as_str),
        Some("call-1")
    );
    let state = scripted.state();
    assert_eq!(state.failed.len(), 1);
    assert_eq!(state.failed[0].0, "adapter exploded");
    assert_eq!(
        state.failed[0].1["scripted_enrichment"],
        JsonValue::Bool(true)
    );
    assert_eq!(
        state.failed[0].1["litellm_call_id"].as_str(),
        Some("call-1")
    );
}

#[tokio::test]
async fn a_failure_without_an_error_type_gets_the_openai_mapping() {
    let scripted = support::scripted();
    scripted.state().failure = Some(support::proxy_error("429", "", "too many requests"));
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.error_type, "rate_limit_error");
    assert_eq!(error.code, "429");
}

#[tokio::test]
async fn a_failure_with_a_non_numeric_code_becomes_a_server_error() {
    let scripted = support::scripted();
    scripted.state().failure = Some(support::proxy_error("boom", "", "no status"));
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.code, "500");
    assert_eq!(error.error_type, "internal_server_error");
}

#[tokio::test]
async fn routing_message_no_deployments_available() {
    let scripted = support::scripted();
    scripted.state().failure = Some(support::proxy_error(
        "500",
        "internal_server_error",
        "No deployments available for selected model",
    ));
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.code, "429");
}

#[tokio::test]
async fn routing_message_no_healthy_deployment_available() {
    let scripted = support::scripted();
    scripted.state().failure = Some(support::proxy_error(
        "500",
        "internal_server_error",
        "No healthy deployment available",
    ));
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.code, "429");
}

#[tokio::test]
async fn routing_message_tags_configuration() {
    let scripted = support::scripted();
    scripted.state().failure = Some(support::proxy_error(
        "500",
        "internal_server_error",
        "Not allowed to access model due to tags configuration",
    ));
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.code, "401");
}

#[tokio::test]
async fn the_model_not_found_error_carries_the_call_id() {
    let scripted = support::scripted();
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    scripted.state().router = None;
    let mut request = support::request(r#"{"model": "missing"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.code, "400");
    assert_eq!(
        error.headers.get("x-litellm-call-id").map(String::as_str),
        Some("call-1")
    );
    assert_eq!(scripted.state().failed.len(), 1);
}
