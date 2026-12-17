#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;

use super::{PostCallHookError, ProxyPostCallHook};
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook as _;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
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

// What ProxyLogging handed the success hook: the request data, the key as LiteLLM would dump it, and the response.
struct Seen {
    data: JsonMap,
    key: JsonValue,
    response: JsonValue,
}

#[derive(Default)]
struct CapturingHooks {
    seen: Mutex<Option<Seen>>,
}

impl ProxyHooks for CapturingHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        Box::pin(async move { Ok(call.data) })
    }

    fn during_call_hook<'call>(
        &'call self,
        _call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(async { Ok(()) })
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        let seen = Seen {
            data: call.data.clone(),
            key: serde_json::to_value(call.key).unwrap(),
            response: call.response.clone(),
        };
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(seen);
        let response = call.response;
        Box::pin(async move { Ok(response) })
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        _input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        Box::pin(async { None })
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(async { BTreeMap::new() })
    }

    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}

#[tokio::test]
async fn the_post_call_hook_hands_the_request_data_and_key_to_the_proxy_hooks() {
    let harness = proxy_logging().unwrap();
    let hooks = Arc::new(CapturingHooks::default());
    let installed: Arc<dyn ProxyHooks> = Arc::clone(&hooks);
    install_hooks_service(&harness.logging, installed);
    let hook = ProxyPostCallHook {
        logging: harness.logging,
    };
    let answer = hook
        .post_call_success_hook(&request_data(), &key_fields(), synthetic_response())
        .await
        .unwrap();
    assert_eq!(answer, synthetic_response());
    let seen = hooks
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .unwrap();
    let model = JsonValue::String("anthropic.claude-v2".to_owned());
    assert_eq!(seen.data.get("model"), Some(&model));
    let user = JsonValue::String("user-1".to_owned());
    assert_eq!(seen.key.get("user_id"), Some(&user));
    assert_eq!(
        seen.response,
        serde_json::to_value(synthetic_response()).unwrap()
    );
}
