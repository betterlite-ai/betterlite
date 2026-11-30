use betterlite_config::sections::settings::JsonValue;

use super::support;

#[tokio::test]
async fn the_hook_runs_with_the_text_completion_call_type() {
    let scripted = support::scripted();
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let state = scripted.state();
    assert_eq!(state.pre_call_calls.len(), 1);
    assert_eq!(state.pre_call_calls[0].0, "text_completion");
    drop(state);
    assert_eq!(
        support::first_adapter_data(&scripted)["scripted_pre_call"],
        JsonValue::String("text_completion".to_owned())
    );
}

#[tokio::test]
async fn the_hook_sees_the_enriched_and_aliased_data() {
    let scripted = support::scripted();
    let mut service = support::service(&scripted);
    service
        .model_alias_map
        .insert("gpt-4".to_owned(), "aliased-model".to_owned());
    let (endpoint, _adapter_id) = support::adapter_endpoint_with(
        &scripted,
        service,
        support::params(support::ADAPTER_TARGET),
    );
    scripted.state().router = Some(support::router());
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let state = scripted.state();
    let data = &state.pre_call_calls[0].1;
    assert_eq!(data["scripted_enrichment"], JsonValue::Bool(true));
    assert_eq!(data["litellm_call_id"].as_str(), Some("call-1"));
    assert_eq!(data["model"].as_str(), Some("aliased-model"));
}

#[tokio::test]
async fn a_failing_hook_stops_the_request() {
    let scripted = support::scripted();
    scripted.state().pre_call_failure =
        Some(support::proxy_error("500", "hook_error", "the hook failed"));
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.message, "the hook failed");
    assert_eq!(error.error_type, "hook_error");
    let state = scripted.state();
    assert!(state.adapter_called.is_empty());
    assert_eq!(state.failed.len(), 1);
}

#[tokio::test]
async fn the_hook_does_not_run_when_the_body_is_not_json() {
    let scripted = support::scripted();
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request("not json");
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert!(scripted.state().pre_call_calls.is_empty());
}
