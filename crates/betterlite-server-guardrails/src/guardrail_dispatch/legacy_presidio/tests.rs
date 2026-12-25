#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_guardrails::presidio_response::wire::ResponseBody;
use serde_json::value::RawValue;

use super::{LegacyPresidio, legacy_presidio};
use crate::guardrail_dispatch::callback::LiveCallback;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::tests::caller;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrails::callback_caps::traits::{GuardrailCallback as _, ProxyCallback as _};

const REQUEST: &str =
    r#"{"model":"gpt-4o","messages":[{"role":"user","content":"call me at 555-0100"}]}"#;
const RESPONSE: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"call <PHONE_NUMBER_1>"},"finish_reason":"stop"}]}"#;
const MOCK_MASK: &str = r#","mock_redacted_text":{"text":"MASKED","items":[]}"#;
const MASKED: &str = r#""content":"MASKED""#;
const UNMASKED: &str = r#""content":"call me at 555-0100""#;

// the legacy callback over the test ports, whose secrets fill both Presidio bases
async fn built(extras: &str, logging_only: bool) -> Arc<LiveCallback> {
    let body = format!(r#"{{"guardrail":"presidio","mode":[]{extras}}}"#);
    let legacy = LegacyPresidio {
        params: decode_litellm_params(body.as_bytes()).unwrap(),
        logging_only,
    };
    legacy_presidio(&ports(), &legacy).await.unwrap()
}

fn request() -> BTreeMap<String, GuardrailValue> {
    serde_json::from_str(REQUEST).unwrap()
}

// the request as JSON text, so a test can look for the message content it expects
fn written(data: &BTreeMap<String, GuardrailValue>) -> String {
    serde_json::to_string(data).unwrap()
}

#[tokio::test]
async fn the_callback_is_the_presidio_class_with_no_guardrail_name() {
    let callback = built("", false).await;
    assert_eq!(callback.class_name(), "_OPTIONAL_PresidioPIIMasking");
    assert_eq!(callback.guardrail_name(), None);
    assert!(!callback.base.settings.default_on);
    assert!(!callback.event_hook_is_set());
}

#[tokio::test]
async fn without_logging_only_pre_call_masks_the_request() {
    let callback = built(MOCK_MASK, false).await;
    let mut data = request();
    callback
        .live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap();
    assert!(written(&data).contains(MASKED));
}

#[tokio::test]
async fn with_logging_only_pre_call_leaves_the_request_and_the_logging_hook_masks() {
    let callback = built(MOCK_MASK, true).await;
    assert!(callback.event_hook_is_set());
    let mut data = request();
    callback
        .live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap();
    assert!(written(&data).contains(UNMASKED));
    let LiveGuardrail::Presidio(guard) = callback.live.as_ref() else {
        panic!("the callback holds the Presidio class");
    };
    let raw = RawValue::from_string(RESPONSE.to_owned()).unwrap();
    let mut body = ResponseBody::from_raw(raw).unwrap();
    guard
        .async_logging_hook(&mut data, &mut body, "acompletion")
        .await
        .unwrap();
    assert!(written(&data).contains(MASKED));
}

#[tokio::test]
async fn output_parse_pii_restores_the_response() {
    let callback = built(r#","output_parse_pii":true"#, false).await;
    let mut data: BTreeMap<String, GuardrailValue> =
        serde_json::from_str(r#"{"metadata":{"pii_tokens":{"<PHONE_NUMBER_1>":"555-0100"}}}"#)
            .unwrap();
    let mut response: GuardrailValue = serde_json::from_str(RESPONSE).unwrap();
    let restored = callback
        .live
        .post_call_success(None, &mut data, Some(&mut response))
        .await
        .unwrap()
        .expect("the response comes back");
    let text = serde_json::to_string(&restored).unwrap();
    assert!(text.contains(r#""content":"call 555-0100""#));
}
