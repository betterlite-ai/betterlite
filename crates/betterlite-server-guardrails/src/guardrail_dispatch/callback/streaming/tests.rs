#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::unified_dispatch::flags::{
    STREAMING_END_OF_STREAM_ONLY, STREAMING_SAMPLING_RATE, STREAMING_TRANSFORM_MODE,
};
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::guardrail_dispatch::callback::LiveCallback;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::tests::test_ports::{clock, ports, stream_parts};
use crate::guardrail_dispatch::tests::{install, runtime};
use crate::guardrail_dispatch::vendor_hook::VendorHook;
use crate::guardrails::callback_caps::errors::GuardrailGateError;
use crate::guardrails::callback_caps::traits::{GuardrailCallback, GuardrailEvent, HookOverrides};

struct PlainHook;

impl VendorHook for PlainHook {
    fn class_name(&self) -> &'static str {
        "PlainHook"
    }

    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }
}

struct PlainCallback;

impl GuardrailCallback for PlainCallback {
    fn guardrail_name(&self) -> Option<&str> {
        None
    }

    fn run_in_parallel(&self) -> bool {
        false
    }

    fn scan_raw_request(&self) -> bool {
        false
    }

    fn use_native_during_call_hook(&self) -> bool {
        false
    }

    fn event_hook_is_set(&self) -> bool {
        true
    }

    fn moderation_check(&self) -> Option<&str> {
        None
    }

    fn should_run_guardrail(
        &self,
        _data: &JsonMap,
        _event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        Ok(true)
    }

    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}
}

#[test]
fn a_vendor_hook_without_attributes_answers_empty() {
    assert_eq!(PlainHook.streaming_attributes(), BTreeMap::new());
}

#[test]
fn a_callback_without_attributes_answers_empty() {
    assert_eq!(PlainCallback.streaming_attributes(), BTreeMap::new());
}

async fn held_callback(id: &str, params: &str) -> LiveCallback {
    let (held, store) = runtime(ports());
    install(&held, id, params).await;
    let callback = {
        let handler = held.handler().read().await;
        held.registry()
            .get_initialized_guardrail_callback(&handler, &format!("guard-{id}"))
            .unwrap()
    };
    let base = callback.base.clone();
    let live = LiveGuardrail::build(&callback, &store.ports).await.unwrap();
    LiveCallback {
        live: Arc::new(live),
        base: Arc::new(base),
        token: PreCallToken("stream".to_owned()),
        scoping: CallbackScoping::default(),
        stream_parts: stream_parts(),
        clock: clock(),
    }
}

#[tokio::test]
async fn generic_guardrail_api_answers_configured_sampling_rate() {
    let callback = held_callback(
        "generic",
        r#"{"guardrail":"generic_guardrail_api","mode":"pre_call","api_base":"https://generic.test","streaming_sampling_rate":2}"#,
    )
    .await;
    assert_eq!(
        callback.streaming_attributes(),
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(false),
            ),
            (
                STREAMING_SAMPLING_RATE.to_owned(),
                GuardrailValue::UnsignedInteger(2),
            ),
            (
                STREAMING_TRANSFORM_MODE.to_owned(),
                GuardrailValue::Text("block_only".to_owned()),
            ),
        ])
    );
}

#[tokio::test]
async fn held_gray_swan_answers_its_two_attributes() {
    let callback = held_callback(
        "grayswan",
        r#"{"guardrail":"grayswan","mode":"pre_call","api_base":"https://grayswan.test","api_key":"test-key","streaming_end_of_stream_only":true,"streaming_sampling_rate":2}"#,
    )
    .await;
    assert_eq!(
        callback.streaming_attributes(),
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(true),
            ),
            (
                STREAMING_SAMPLING_RATE.to_owned(),
                GuardrailValue::UnsignedInteger(2),
            ),
        ])
    );
}

#[tokio::test]
async fn tool_policy_answers_no_attributes() {
    let callback =
        held_callback("policy", r#"{"guardrail":"tool_policy","mode":"pre_call"}"#).await;
    assert_eq!(callback.streaming_attributes(), BTreeMap::new());
}
