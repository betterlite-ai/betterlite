use std::time::Duration;

use betterlite_http_fixture::{reply::reply, server::serve as serve_http};
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use rstest::rstest;

use super::{AZURE_SETTINGS, HOSTED_CHAT_REPLY, exchange, sent_json, text_exchange};
use crate::routes::chat::call_hooks::tests::{hooked_app, posted};

#[tokio::test]
async fn azure_metadata_stays_with_the_proxy() {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_CHAT_REPLY,
    );
    let served = serve_http(response, Duration::ZERO).unwrap();
    let extra = format!("      metadata: {{trace: deployment}}\n{AZURE_SETTINGS}");
    let (app, _state, test) = hooked_app("azure/chat-up", served.address, &extra).await;
    let caller = caller_through_key_stage(
        r#"{"api_key":"sk-virtual","user_id":"private-owner","spend":3.25}"#,
    );
    let body = r#"{"model":"routed","prompt":"hello","metadata":{"trace":"private-trace"}}"#;
    let mut request = posted("/v1/completions", body);
    request.extensions_mut().insert(caller);
    let sent = exchange(app, request, served).await.unwrap();
    assert!(sent.line.contains("/chat/completions?api-version="));
    let seen = test.hooks.pre_call_data();
    let metadata = &seen.first().unwrap().as_ref().unwrap()["metadata"];
    assert_eq!(metadata["trace"], "private-trace");
    assert_eq!(metadata["user_api_key_user_id"], "private-owner");
    assert_eq!(metadata["user_api_key_spend"].as_f64(), Some(3.25_f64));
    assert!(!sent.body.contains("metadata"));
    assert!(!sent.body.contains("private-trace"));
    assert!(!sent.body.contains("private-owner"));
    assert!(!sent.body.contains("user_api_key_spend"));
}

#[tokio::test]
async fn azure_drops_text_extras_before_merging_the_body() {
    let extra = format!("      best_of: 2\n      echo: true\n{AZURE_SETTINGS}");
    let body = r#"{
        "model":"routed","prompt":"hello","verbosity":"low","drop_params":true,"logprobs":3,
        "guided_choice":["a","b"],"guided_json":{"type":"object","description":"remove"},
        "additional_drop_params":["echo","guided_choice","extra_body.guided_json.description"]
    }"#;
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["best_of"], 2_i64);
    assert_eq!(payload["logprobs"], 3_i64);
    assert_eq!(payload["guided_json"]["type"], "object");
    assert!(payload["guided_json"].get("description").is_none());
    assert!(payload.get("echo").is_none(), "{payload}");
    assert!(payload.get("guided_choice").is_none(), "{payload}");
    assert!(payload.get("verbosity").is_none(), "{payload}");
    assert!(payload.get("additional_drop_params").is_none(), "{payload}");
    assert!(payload.get("drop_params").is_none(), "{payload}");
}

#[rstest]
#[case::gpt5("azure/gpt-5", "verbosity")]
#[case::o_series("azure/o3-mini", "reasoning_effort")]
#[tokio::test]
async fn azure_keeps_native_reasoning_options(#[case] model: &str, #[case] name: &str) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","{name}":"low","allowed_openai_params":[]}}"#
    );
    let (result, _test) =
        text_exchange("stepped", model, AZURE_SETTINGS, &body, HOSTED_CHAT_REPLY).await;
    assert_eq!(sent_json(result)[name], "low");
}
