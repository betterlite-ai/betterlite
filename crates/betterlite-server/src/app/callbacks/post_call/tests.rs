#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;

use super::{PostCallHookError, ProxyPostCallHook};
use crate::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook as _;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::testing::proxy_logging;

fn request_data() -> BTreeMap<String, GuardrailValue> {
    BTreeMap::from([(
        "model".to_owned(),
        GuardrailValue::Text("anthropic.claude-v2".to_owned()),
    )])
}

fn key_fields() -> BTreeMap<String, GuardrailValue> {
    BTreeMap::from([(
        "user_id".to_owned(),
        GuardrailValue::Text("user-1".to_owned()),
    )])
}

fn synthetic_response() -> GuardrailValue {
    GuardrailValue::Object(BTreeMap::from([(
        "content".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Object(BTreeMap::from([
            ("type".to_owned(), GuardrailValue::Text("text".to_owned())),
            (
                "text".to_owned(),
                GuardrailValue::Text("hello <PERSON>".to_owned()),
            ),
        ]))]),
    )]))
}

#[tokio::test]
async fn the_post_call_hook_returns_the_hook_answer() {
    let harness = proxy_logging().unwrap();
    harness
        .hooks
        .set_success(Ok(JsonValue::String("hello Jane".to_owned())));
    let hook = ProxyPostCallHook {
        logging: harness.logging,
    };
    let answer = hook
        .post_call_success_hook(&request_data(), &key_fields(), synthetic_response())
        .await
        .unwrap();
    assert_eq!(answer, GuardrailValue::Text("hello Jane".to_owned()));
    assert_eq!(harness.hooks.calls().successes, 1);
}

#[tokio::test]
async fn the_post_call_hook_carries_the_response_it_was_given() {
    let harness = proxy_logging().unwrap();
    let hook = ProxyPostCallHook {
        logging: harness.logging,
    };
    let answer = hook
        .post_call_success_hook(&request_data(), &key_fields(), synthetic_response())
        .await
        .unwrap();
    assert_eq!(answer, synthetic_response());
}

#[tokio::test]
async fn the_post_call_hook_returns_the_hook_error_unchanged() {
    let harness = proxy_logging().unwrap();
    let raised = ProxyHookError::Http {
        status: 400,
        detail: "the response names a person".to_owned(),
    };
    harness.hooks.set_success(Err(raised.clone()));
    let hook = ProxyPostCallHook {
        logging: harness.logging,
    };
    let error = hook
        .post_call_success_hook(&request_data(), &key_fields(), synthetic_response())
        .await
        .unwrap_err();
    let PostCallHookError::Hook(returned) = error else {
        panic!("the hook error was rewrapped: {error}");
    };
    assert_eq!(returned, raised);
}

#[tokio::test]
async fn key_fields_that_make_no_key_never_reach_the_hook() {
    let harness = proxy_logging().unwrap();
    let hook = ProxyPostCallHook {
        logging: harness.logging,
    };
    let fields = BTreeMap::from([("api_key".to_owned(), GuardrailValue::SignedInteger(5_i64))]);
    let error = hook
        .post_call_success_hook(&request_data(), &fields, synthetic_response())
        .await
        .unwrap_err();
    assert!(matches!(error, PostCallHookError::Key(_)));
    assert_eq!(harness.hooks.calls().successes, 0);
}
