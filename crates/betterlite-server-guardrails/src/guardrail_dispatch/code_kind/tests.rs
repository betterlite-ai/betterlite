#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr;
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::Settings;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_guardrails::custom_code::config::CustomCodeGuardrailParams;
use betterlite_guardrails::custom_code::runtime::CallArguments;
use betterlite_guardrails::custom_code::{CustomCodeGuardrail, initialize_guardrail};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::{GuardrailFailure, ModifyResponseFailure};
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_logging::rubrik_delivery::clock::Clock as _;
use betterlite_logging::rubrik_delivery::clock::SystemClock;
use indexmap::IndexMap;
use rstest::rstest;

use super::super::apply_vendors::APPLY_ONLY;
use super::super::classes::GuardrailClasses;
use super::super::collected::Collected;
use super::super::live::LiveGuardrail;
use super::super::tests::test_ports::{RecordingModuleHost, code_hosts, ports};
use super::super::tests::{install, row, runtime};
use super::build;

const SOURCE: &str = "def apply_guardrail(inputs, request_data, input_type):\n    return allow()\n";
const PARAMS: &str = r#"{"guardrail":"custom_code","mode":"pre_call","custom_code":"def apply_guardrail(inputs, request_data, input_type):\n    return allow()\n"}"#;
const NO_CODE: &str = r#"{"guardrail":"custom_code","mode":"pre_call"}"#;
const SYNTAX: &str =
    r#"{"guardrail":"custom_code","mode":"pre_call","custom_code":"def apply_guardrail(:\n"}"#;

type Outcome = Result<GuardrailApiInputs, GuardrailFailure>;

fn text(value: &str) -> GuardrailValue {
    GuardrailValue::Text(value.to_owned())
}

fn object(fields: &[(&str, GuardrailValue)]) -> BTreeMap<String, GuardrailValue> {
    fields
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn inputs() -> GuardrailApiInputs {
    GuardrailApiInputs {
        texts: Some(vec!["hello".to_owned()]),
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: Some("gpt-test".to_owned()),
        stream_holdback_chars: None,
    }
}

async fn held(reply: GuardrailValue) -> (Arc<RecordingModuleHost>, Arc<LiveGuardrail>) {
    let (module, hosts) = code_hosts(reply);
    let mut settings = ports();
    settings.custom_code = hosts;
    let (registry, store) = runtime(settings);
    install(&registry, "code", PARAMS).await;
    let live = GuardrailClasses::new(registry, store)
        .live("code")
        .await
        .unwrap();
    (module, live)
}

async fn apply(
    reply: &[(&str, GuardrailValue)],
    input_type: GuardrailInputType,
) -> (Outcome, Object) {
    let (_module, live) = held(GuardrailValue::Object(object(reply))).await;
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("expected a vendor guardrail");
    };
    let mut data = object(&[("model", text("gpt-test"))]);
    let outcome = hook
        .apply_guardrail(inputs(), &mut data, input_type, None)
        .await;
    (outcome, data)
}

#[tokio::test]
async fn code_kind_block_on_a_response_answers_400_with_the_detail() {
    let detection = object(&[("rule", text("secret"))]);
    let reply = [
        ("action", text("block")),
        ("reason", text("no secrets")),
        ("detection_info", GuardrailValue::Object(detection.clone())),
    ];
    let (outcome, _data) = apply(&reply, GuardrailInputType::Response).await;
    let expected = GuardrailFailure::HttpObject {
        status: 400_u16,
        detail: IndexMap::from([
            ("error".to_owned(), text("no secrets")),
            ("guardrail".to_owned(), text("guard-code")),
            (
                "detection_info".to_owned(),
                GuardrailValue::Object(detection),
            ),
        ]),
    };
    assert_eq!(outcome, Err(expected));
}

#[tokio::test]
async fn code_kind_block_on_a_request_passes_the_reason_through() {
    let detection = object(&[("rule", text("secret"))]);
    let reply = [
        ("action", text("block")),
        ("reason", text("no secrets")),
        ("detection_info", GuardrailValue::Object(detection.clone())),
    ];
    let (outcome, data) = apply(&reply, GuardrailInputType::Request).await;
    let expected = ModifyResponseFailure {
        message: "no secrets".to_owned(),
        model: "gpt-test".to_owned(),
        request_data: data,
        guardrail_name: Some("guard-code".to_owned()),
        detection_info: detection,
        original_response: None,
    };
    assert_eq!(
        outcome,
        Err(GuardrailFailure::ModifyResponse(Box::new(expected)))
    );
}

#[tokio::test]
async fn code_kind_modify_replaces_the_texts_and_keeps_the_rest() {
    let reply = [
        ("action", text("modify")),
        ("texts", GuardrailValue::Array(vec![text("[redacted]")])),
    ];
    let (outcome, _data) = apply(&reply, GuardrailInputType::Request).await;
    let mut expected = inputs();
    expected.texts = Some(vec!["[redacted]".to_owned()]);
    assert_eq!(outcome, Ok(expected));
}

#[tokio::test]
async fn code_kind_allow_returns_the_inputs_and_runs_the_loaded_code() {
    let (module, live) = held(GuardrailValue::Object(object(&[("action", text("allow"))]))).await;
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("expected a vendor guardrail");
    };
    assert_eq!(hook.class_name(), "CustomCodeGuardrail");
    assert_eq!(hook.overrides(), APPLY_ONLY);
    let mut data = object(&[("model", text("gpt-test"))]);
    let outcome = hook
        .apply_guardrail(inputs(), &mut data, GuardrailInputType::Request, None)
        .await;
    assert_eq!(outcome, Ok(inputs()));
    assert_eq!(
        *module
            .sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        [SOURCE]
    );
    let calls = module.calls.lock().unwrap_or_else(PoisonError::into_inner);
    let sent = object(&[
        ("model", text("gpt-test")),
        ("texts", GuardrailValue::Array(vec![text("hello")])),
    ]);
    let [
        CallArguments {
            inputs: GuardrailValue::Object(called),
            input_type: GuardrailInputType::Request,
            ..
        },
    ] = calls.as_slice()
    else {
        panic!("expected one request call, got {calls:?}");
    };
    assert_eq!(*called, sent);
}

#[tokio::test]
async fn code_kind_flag_stamps_the_record_with_the_wall_clock() {
    let reply = [("action", text("flag")), ("reason", text("odd"))];
    let (outcome, data) = apply(&reply, GuardrailInputType::Request).await;
    assert_eq!(outcome, Ok(inputs()));
    let Some(GuardrailValue::Object(metadata)) = data.get("metadata") else {
        panic!("expected the flag record under metadata, got {data:?}");
    };
    let Some(GuardrailValue::Array(records)) =
        metadata.get("standard_logging_guardrail_information")
    else {
        panic!("expected a flag record list, got {metadata:?}");
    };
    let [GuardrailValue::Object(record)] = records.as_slice() else {
        panic!("expected one flag record, got {records:?}");
    };
    let Some(GuardrailValue::Decimal(started)) = record.get("start_time") else {
        panic!("expected a start time, got {record:?}");
    };
    // time.time() is seconds since the epoch, so any run after 2023 reads above this
    assert!(*started > 1_700_000_000.0_f64, "{started}");
}

#[rstest]
#[case::no_custom_code(
    Some("guard-code"),
    NO_CODE,
    "Custom code guardrail requires 'custom_code' in litellm_params"
)]
#[case::no_guardrail_name(None, PARAMS, "Custom code guardrail requires a guardrail_name")]
#[case::zero_timeout(
    Some("guard-code"),
    r#"{"guardrail":"custom_code","mode":"pre_call","custom_code":"x = 1","timeout":0}"#,
    "execution_timeout must be positive, got 0"
)]
fn code_kind_missing_fields_stop_the_build_with_litellms_message(
    #[case] name: Option<&str>,
    #[case] params: &str,
    #[case] message: &str,
) {
    let mut base = GuardrailBase::new(GuardrailSettings::default(), false).unwrap();
    base.settings.guardrail_name = name.map(str::to_owned);
    let litellm = decode_litellm_params(params.as_bytes()).unwrap();
    let Err(error) = build(&ports(), &litellm, &base) else {
        panic!("the build must fail");
    };
    assert_eq!(error.to_string(), message);
    assert!(matches!(error, ClassBuildError::CodeKind(_)));
    assert!(error.skips_startup());
}

#[tokio::test]
async fn code_kind_a_missing_field_skips_the_guardrail_at_startup() {
    let (registry, store) = runtime(ports());
    let config = Settings {
        guardrails: vec![row("code", NO_CODE)],
        rejected: Vec::new(),
    };
    start_from_config(&registry, &config).await.unwrap();
    assert!(
        GuardrailClasses::new(registry, store)
            .live("code")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn code_kind_a_syntax_error_stops_startup() {
    let (registry, _store) = runtime(ports());
    let config = Settings {
        guardrails: vec![row("code", SYNTAX)],
        rejected: Vec::new(),
    };
    let message = start_from_config(&registry, &config)
        .await
        .unwrap_err()
        .to_string();
    assert!(message.contains("guard-code"), "{message}");
    assert!(message.contains("Syntax error in custom code"), "{message}");
}

#[tokio::test]
async fn code_kind_classes_hand_the_test_route_the_kind_hosts() {
    let (module, hosts) = code_hosts(GuardrailValue::Null);
    let sandbox = Arc::clone(&hosts.sandbox);
    let mut settings = ports();
    settings.custom_code = hosts;
    let (registry, store) = runtime(settings);
    install(&registry, "code", PARAMS).await;
    let classes = GuardrailClasses::new(registry, store);
    let shared = classes.custom_code();
    assert!(ptr::addr_eq(
        Arc::as_ptr(&shared.sandbox),
        Arc::as_ptr(&sandbox)
    ));
    assert!(ptr::addr_eq(
        Arc::as_ptr(&shared.module),
        Arc::as_ptr(&module)
    ));
    assert_eq!(
        *module
            .sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        [SOURCE]
    );
}

#[test]
fn code_kind_collected_registers_the_guardrail_the_initializer_returns() {
    let (_host, hosts) = code_hosts(GuardrailValue::Null);
    let params = CustomCodeGuardrailParams {
        custom_code: Some(SOURCE.to_owned()),
        guardrail_name: Some("guard-code".to_owned()),
        timeout: None,
    };
    let mut collected = Collected::<CustomCodeGuardrail>(None);
    let Ok(guard) = initialize_guardrail(
        params,
        hosts.module,
        || SystemClock.now_unix(),
        &mut collected,
    ) else {
        panic!("the guardrail must build");
    };
    let registered = collected.0.unwrap();
    assert!(Arc::ptr_eq(&registered, &guard));
}
