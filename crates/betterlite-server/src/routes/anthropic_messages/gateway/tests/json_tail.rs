use betterlite_core::api::messages_native_call::MessagesConfigSelector as _;
use betterlite_core::messages_host_binding::MessagesHostConfig;
use betterlite_models::identity::provider_id::ProviderId;

use super::{
    GatewayMessagesConfig, GatewayMessagesDispatch, MESSAGE, answer_of, answering, clock,
    gateway_selector, load, no_interceptors, object, text_of,
};
use crate::messages_call::outcome::MessagesDispatch as _;
use crate::routes::tests::state_for;

#[rstest::rstest]
#[case::meta("meta", ProviderId::Meta)]
#[case::prism("prism", ProviderId::Prism)]
#[case::cortecs("cortecs", ProviderId::Cortecs)]
#[case::sail("sail", ProviderId::Sail)]
fn the_selector_sends_each_registered_json_messages_provider_natively(
    #[case] provider: &str,
    #[case] expected: ProviderId,
) {
    let selector = gateway_selector();
    assert!(matches!(
        selector.select(provider, "claude-3-haiku"),
        Some(GatewayMessagesConfig::Host(MessagesHostConfig::Json(policy)))
            if policy.descriptor.provider == expected
    ));
}

#[test]
fn a_json_provider_without_messages_leaves_the_call_to_the_chat_bridge() {
    assert!(gateway_selector().select("publicai", "gpt-4o").is_none());
}

#[tokio::test]
async fn a_json_messages_provider_forwards_to_its_messages_path() {
    let upstream = answering(MESSAGE);
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = object(&format!(
        r#"{{"model":"cortecs/claude-sonnet-4","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{api_base}","api_key":"sk-upstream"}}"#
    ));
    let body = answer_of(dispatch.dispatch(data, None).await.unwrap());
    assert_eq!(text_of(&body), Some("hello"));
    let request = upstream.finish().unwrap();
    assert!(request.line.starts_with("POST /v1/messages "));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-upstream")
    );
}

#[tokio::test]
async fn an_openai_like_deployment_passes_the_request_through_to_messages() {
    let upstream = answering(MESSAGE);
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = object(&format!(
        r#"{{"model":"openai/gpt-4o-mini","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{api_base}","api_key":"sk-upstream","model_info":{{"supported_endpoints":["/v1/messages"]}}}}"#
    ));
    let body = answer_of(dispatch.dispatch(data, None).await.unwrap());
    assert_eq!(text_of(&body), Some("hello"));
    let request = upstream.finish().unwrap();
    assert!(request.line.starts_with("POST /v1/messages "));
    assert!(request.body.contains("hello"));
}
