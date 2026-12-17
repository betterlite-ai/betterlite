#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_records::record::GuardrailStatus;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::model_armor_error::ModelArmorBuildError;
use betterlite_guardrails::hook_initializers::model_armor::ModelArmorArgs;
use betterlite_vertex::token_cache::executor::CredentialExecutor;
use secrecy::SecretString;

use self::support::{
    CREDENTIALS, FakeExecutor, applied_names, armor, armor_for, array, assert_responses_scan, at,
    blocked, config, has_bucket_key, joined_text, json_items, json_values, object_from,
    prompt_data, serve, stream_json, stream_text, stream_through, text, text_at, value,
};
use super::super::classes::GuardrailClasses;
use super::super::live::LiveGuardrail;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrail_dispatch::tests::{caller, install, runtime};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

const ID: &str = "armor";
const MALFORMED_CREDENTIALS: &str = r#"{"type":"authorized_user","client_id":"client","client_secret":"CLIENTSECRET","refresh_token":"REFRESHTOKEN","token_uri":7}"#;
const CLEAN: &str = r#"{"sanitizationResult":{"filterResults":{}}}"#;
const BLOCKED: &str = r#"{"sanitizationResult":{"filterResults":{"rai":{"raiFilterResult":{"matchState":"MATCH_FOUND"}}}}}"#;
const SANITIZED: &str = r#"{"sanitizationResult":{"filterResults":{"sdp":{"sdpFilterResult":{"deidentifyResult":{"matchState":"MATCH_FOUND","data":{"text":"masked text"}}}}}}}"#;
const SANITIZED_EMPTY: &str = r#"{"sanitizationResult":{"filterResults":{"sdp":{"sdpFilterResult":{"deidentifyResult":{"matchState":"MATCH_FOUND","data":{"text":""}}}}}}}"#;
const API_ERROR: &str = r#"{"error":"bad"}"#;

const ARMOR_HOOKS: HookOverrides = HookOverrides {
    apply_guardrail: true,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: true,
        moderation: true,
    },
    post_call: PostCallHooks {
        success: true,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: false,
        iterator: true,
    },
};

const CHAT_STREAM: &str = r#"[
{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello"}}]},
{"choices":[{"index":0,"delta":{"content":" world"}}]},
{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}
]"#;

const RESPONSES_STREAM: &str = r#"[
{"type":"response.output_text.delta","item_id":"m1","output_index":0,"content_index":0,"delta":"hello"},
{"type":"response.output_text.delta","item_id":"m2","output_index":1,"content_index":0,"delta":"appended"},
{"type":"response.completed","response":{"output":[
{"type":"message","content":[{"type":"output_text","text":"hello"},{"type":"output_text","text":""}]},
{"type":"function_call","id":"fc_1","call_id":"call_1","name":"lookup","arguments":"{\"q\":1}","provider_specific_fields":{"vendor":"x"}},
{"type":"custom_tool_call","id":"ct_1","call_id":"call_0","name":"patcher","input":"raw","provider_specific_fields":{}},
{"type":"function_call","id":"fc_2","call_id":"call_abc","name":"","arguments":""},
{"type":"function_call","id":"fc_3","call_id":"other","name":"dash","arguments":"{}"},
{"type":"function_call","id":"fc_4","call_id":"call_","name":"empty","arguments":"{}"},
{"type":"custom_tool_call","input":"x","provider_specific_fields":"ignored"},
{"type":"message","content":"plain"}
]}}
]"#;

const ANTHROPIC_SSE: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-3","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}}

event: message_stop
data: {"type":"message_stop"}

"#;

const BLOCKED_SSE_FRAME: &str = "data: {\"error\":{\"code\":\"400\",\"message\":\"Streaming response blocked by Model Armor\"}}\n\n";
const API_ERROR_FRAME: &str =
    "data: {\"error\":{\"code\":\"500\",\"message\":\"Model Armor API error (upstream 500)\"}}\n\n";
const ANTHROPIC_BLOCKED_FRAME: &str = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"guardrail_error\",\"message\":\"Streaming response blocked by Model Armor\"}}\n\n";
const TERMINAL_ERROR_SSE: &str = "data: {\"error\":{\"message\":\"blocked\"}}\n\n";
const OPAQUE_SSE: &str = "data: {\"hello\":1}\n\n";

fn armor_args() -> ModelArmorArgs {
    ModelArmorArgs {
        guardrail_name: "guard-armor".to_owned(),
        template_id: Some("template".to_owned()),
        project_id: Some(text("project")),
        location: Some("us-central1".to_owned()),
        credentials: Some(SecretString::from(CREDENTIALS)),
        api_endpoint: Some("http://127.0.0.1:1".to_owned()),
        default_on: true,
        mask_request_content: None,
        mask_response_content: None,
        fail_on_error: true,
        skip_unscannable_attachments: false,
        sanitize_error_detail: true,
        timeout: None,
        event_hook: LitellmParamsMode::Many(vec!["pre_call".to_owned(), "post_call".to_owned()]),
    }
}

fn base() -> GuardrailBase {
    GuardrailBase::new(GuardrailSettings::default(), false).unwrap()
}

#[tokio::test]
async fn armor_builds_held_guardrail_and_lists_five_hooks() {
    let (held, store) = runtime(ports());
    let params = config("http://127.0.0.1:1", Some(CREDENTIALS), &[]);
    install(&held, ID, &params).await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let live = classes.live(ID).await.unwrap();
    assert!(matches!(live.as_ref(), LiveGuardrail::Vendor(_)));
    assert_eq!(live.overrides(), ARMOR_HOOKS);
    assert_eq!(
        classes.callbacks().callbacks().await[0].class_name(),
        "ModelArmorGuardrail"
    );
}

#[test]
fn armor_build_errors_map_and_skip_startup() {
    let mut project_args = armor_args();
    project_args.project_id = Some(GuardrailValue::SignedInteger(7));
    let Err(project_error) = super::build(&ports(), &project_args, &base()) else {
        panic!("non-string project id built");
    };
    assert!(matches!(
        project_error,
        ClassBuildError::ModelArmor(ModelArmorBuildError::ProjectId)
    ));
    assert!(project_error.skips_startup());

    let mut timeout_args = armor_args();
    timeout_args.timeout = Some(-1.0_f64);
    let Err(timeout_error) = super::build(&ports(), &timeout_args, &base()) else {
        panic!("negative timeout built");
    };
    assert!(matches!(
        timeout_error,
        ClassBuildError::ModelArmor(ModelArmorBuildError::Timeout)
    ));
    assert!(timeout_error.skips_startup());

    let settings = GuardrailSettings {
        supported_event_hooks: Some(vec![GuardrailEventHooks::PreCall]),
        event_hook: Some(LitellmParamsMode::One("post_call".to_owned())),
        guardrail_name: None,
        default_on: false,
        mask_request_content: false,
        mask_response_content: false,
        violation_message_template: None,
        end_session_after_n_fails: None,
        on_violation: None,
        realtime_violation_message: None,
        on_sensitive_data: None,
        sensitive_data_route_to_model: None,
        sticky_session_routing: true,
        run_in_parallel: false,
        scan_raw_request: false,
        only_scan_new_messages: false,
        timeout: None,
        switches: GuardrailSwitches::default(),
    };
    let invalid = GuardrailBase::new(settings, false).unwrap();
    let mut strict = ports();
    strict.strict_modes = true;
    let Err(base_error) = super::build(&strict, &armor_args(), &invalid) else {
        panic!("invalid base built");
    };
    assert!(matches!(
        base_error,
        ClassBuildError::ModelArmor(ModelArmorBuildError::Base(_))
    ));
    assert!(base_error.skips_startup());
}

#[test]
fn armor_build_accepts_missing_project_and_timeout() {
    let mut missing = armor_args();
    missing.project_id = None;
    missing.timeout = None;
    let _absent = super::build(&ports(), &missing, &base()).unwrap();

    let mut null_project = armor_args();
    null_project.project_id = Some(GuardrailValue::Null);
    let _null = super::build(&ports(), &null_project, &base()).unwrap();

    let mut timed = armor_args();
    timed.timeout = Some(2.5_f64);
    let _with_timeout = super::build(&ports(), &timed, &base()).unwrap();
}

#[tokio::test]
async fn armor_pre_call_blocks_flagged_prompt_with_sanitized_detail() {
    let guard = armor(vec![(200, BLOCKED)]).await;
    let mut data = prompt_data("hello");
    let error = guard
        .live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap_err();
    let (status, detail) = blocked(error);
    assert_eq!(status, 400);
    assert_eq!(detail.len(), 1);
    assert_eq!(
        detail.get("error"),
        Some(&text("Content blocked by Model Armor"))
    );
    assert!(!detail.contains_key("model_armor_response"));
    assert_eq!(
        text_at(&data, "metadata", "_model_armor_status"),
        Some("blocked")
    );
    assert!(has_bucket_key(&data, "metadata", "_model_armor_response"));
    assert_eq!(
        applied_names(&data, "metadata"),
        vec!["guard-armor".to_owned()]
    );
    assert!(guard.sink.records().is_empty());
    assert_eq!(guard.fixture.calls(), 1);
    assert_eq!(
        guard.fixture.path(0),
        "/v1/projects/project/locations/us-central1/templates/template:sanitizeUserPrompt"
    );
    assert_eq!(guard.fixture.sent_text(0), "hello");
}

#[tokio::test]
async fn armor_pre_call_passes_clean_prompt_and_records_success() {
    let guard = armor(vec![(200, CLEAN)]).await;
    let mut data = prompt_data("hello");
    let original = data.clone();
    let outcome = guard
        .live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap();
    assert_eq!(outcome, PreCallOutcome::Data(data.clone()));
    assert_eq!(data.get("messages"), original.get("messages"));
    assert_eq!(
        text_at(&data, "metadata", "_model_armor_status"),
        Some("success")
    );
    assert!(has_bucket_key(&data, "metadata", "_model_armor_response"));
    assert!(has_bucket_key(
        &data,
        "metadata",
        "standard_logging_guardrail_information"
    ));
    assert_eq!(
        applied_names(&data, "metadata"),
        vec!["guard-armor".to_owned()]
    );
    let records = guard.sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].guardrail_status, GuardrailStatus::Success);
    assert_eq!(records[0].guardrail_name.as_deref(), Some("guard-armor"));
    assert_eq!(records[0].guardrail_provider, None);
    assert_eq!(guard.fixture.calls(), 1);
    assert_eq!(guard.fixture.sent_text(0), "hello");
}

#[tokio::test]
async fn armor_pre_call_masks_deidentified_prompt_when_masking_on() {
    let guard = armor_for(
        vec![(200, SANITIZED)],
        Some(CREDENTIALS),
        vec!["token"],
        &[("mask_request_content", GuardrailValue::Boolean(true))],
    )
    .await;
    let mut data = prompt_data("hello");
    let outcome = guard
        .live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap();
    assert_eq!(outcome, PreCallOutcome::Data(data.clone()));
    let Some(GuardrailValue::Array(messages)) = data.get("messages") else {
        panic!("messages were dropped");
    };
    assert_eq!(messages.len(), 1);
    let Some(GuardrailValue::Object(message)) = messages.first() else {
        panic!("message was dropped");
    };
    assert_eq!(message.get("content"), Some(&text("masked text")));
    assert_eq!(guard.sink.records().len(), 1);
    assert_eq!(guard.fixture.sent_text(0), "hello");
}

#[tokio::test]
async fn armor_pre_call_blocks_deidentified_prompt_when_masking_off() {
    let guard = armor(vec![(200, SANITIZED)]).await;
    let mut data = prompt_data("hello");
    let original = data.clone();
    let error = guard
        .live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap_err();
    let (status, detail) = blocked(error);
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("error"),
        Some(&text("Content blocked by Model Armor"))
    );
    assert_eq!(data.get("messages"), original.get("messages"));
    assert!(guard.sink.records().is_empty());
    assert_eq!(guard.fixture.sent_text(0), "hello");
}

#[tokio::test]
async fn armor_pre_call_fails_closed_on_api_error() {
    let guard = armor(vec![(500, API_ERROR)]).await;
    let mut data = prompt_data("hello");
    let error = guard
        .live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap_err();
    assert_eq!(
        error,
        GuardrailFailure::Other("Model Armor API error (upstream 500)".to_owned())
    );
    assert_eq!(guard.fixture.calls(), 1);
    assert!(guard.sink.records().is_empty());
}

#[tokio::test]
async fn armor_pre_call_passes_on_api_error_when_fail_open() {
    let guard = armor_for(
        vec![(500, API_ERROR)],
        Some(CREDENTIALS),
        vec!["token"],
        &[("fail_on_error", GuardrailValue::Boolean(false))],
    )
    .await;
    let mut data = prompt_data("hello");
    let original = data.clone();
    let outcome = guard
        .live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap();
    assert_eq!(outcome, PreCallOutcome::Data(data.clone()));
    assert_eq!(data.get("messages"), original.get("messages"));
    assert_eq!(text_at(&data, "metadata", "_model_armor_status"), None);
    assert_eq!(guard.fixture.calls(), 1);
    let records = guard.sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].guardrail_status, GuardrailStatus::Success);
}

#[tokio::test]
async fn armor_pre_call_keeps_detail_unsanitized_when_configured() {
    let guard = armor_for(
        vec![(200, BLOCKED), (500, API_ERROR)],
        Some(CREDENTIALS),
        vec!["token"],
        &[("sanitize_error_detail", GuardrailValue::Boolean(false))],
    )
    .await;
    let mut blocked_data = prompt_data("hello");
    let error = guard
        .live
        .pre_call(&caller(), &mut blocked_data, "acompletion")
        .await
        .unwrap_err();
    let (status, detail) = blocked(error);
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("error"),
        Some(&text("Content blocked by Model Armor"))
    );
    assert!(detail.contains_key("model_armor_response"));

    let mut error_data = prompt_data("hello");
    let api_error = guard
        .live
        .pre_call(&caller(), &mut error_data, "acompletion")
        .await
        .unwrap_err();
    assert_eq!(
        api_error.to_string(),
        "Model Armor API error (upstream 500): {\"error\":\"bad\"}"
    );
    assert_eq!(guard.fixture.calls(), 2);
}

#[tokio::test]
async fn armor_moderation_blocks_flagged_prompt() {
    let guard = armor(vec![(200, BLOCKED)]).await;
    let mut data = prompt_data("hello");
    let error = guard
        .live
        .moderation(None, &mut data, "acompletion")
        .await
        .unwrap_err();
    let (status, detail) = blocked(error);
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("error"),
        Some(&text("Content blocked by Model Armor"))
    );
    assert_eq!(
        text_at(&data, "metadata", "_model_armor_status"),
        Some("blocked")
    );
    assert_eq!(
        applied_names(&data, "metadata"),
        vec!["guard-armor".to_owned()]
    );
    assert!(guard.sink.records().is_empty());
    assert_eq!(guard.fixture.calls(), 1);
    assert_eq!(
        guard.fixture.path(0),
        "/v1/projects/project/locations/us-central1/templates/template:sanitizeUserPrompt"
    );
}

#[tokio::test]
async fn armor_post_call_success_masks_response() {
    let guard = armor_for(
        vec![(200, SANITIZED)],
        Some(CREDENTIALS),
        vec!["token"],
        &[("mask_response_content", GuardrailValue::Boolean(true))],
    )
    .await;
    let mut data = BTreeMap::new();
    let mut response = Some(value(r#"{"choices":[{"message":{"content":"hello"}}]}"#));
    let answered = guard
        .live
        .post_call_success(None, &mut data, response.as_mut())
        .await
        .unwrap();
    let expected = Some(value(
        r#"{"choices":[{"message":{"content":"masked text"}}]}"#,
    ));
    assert_eq!(answered, expected);
    assert_eq!(response, expected);
    let records = guard.sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].guardrail_status, GuardrailStatus::Success);
    assert_eq!(guard.fixture.calls(), 1);
    assert_eq!(
        guard.fixture.path(0),
        "/v1/projects/project/locations/us-central1/templates/template:sanitizeModelResponse"
    );
    assert_eq!(guard.fixture.sent_text(0), "hello");
}

#[tokio::test]
async fn armor_post_call_success_preserves_absent_and_null_responses() {
    let guard = armor(vec![]).await;
    let mut data = BTreeMap::new();
    let mut missing = None;
    let missing_answer = guard
        .live
        .post_call_success(None, &mut data, missing.as_mut())
        .await
        .unwrap();
    assert_eq!(missing_answer, None);
    let mut null_body = GuardrailValue::Null;
    let null_answer = guard
        .live
        .post_call_success(None, &mut data, Some(&mut null_body))
        .await
        .unwrap();
    assert_eq!(null_answer, Some(GuardrailValue::Null));
    assert_eq!(guard.fixture.calls(), 0);
    assert_eq!(guard.executor.load_calls(), 0);
    let records = guard.sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].guardrail_status, GuardrailStatus::Success);
    assert_eq!(records[0].guardrail_provider, None);
    assert!(has_bucket_key(
        &data,
        "metadata",
        "standard_logging_guardrail_information"
    ));
}

#[tokio::test]
async fn armor_post_call_success_reports_without_scanning_non_model_responses() {
    let guard = armor(vec![]).await;
    let mut data = BTreeMap::new();
    let mut no_choices = value(r#"{"output":[]}"#);
    let expected_no_choices = no_choices.clone();
    let no_choices_answer = guard
        .live
        .post_call_success(None, &mut data, Some(&mut no_choices))
        .await
        .unwrap();
    assert_eq!(no_choices_answer, Some(expected_no_choices));
    let mut bad_choices = value(r#"{"choices":"bad"}"#);
    let expected_bad_choices = bad_choices.clone();
    let bad_choices_answer = guard
        .live
        .post_call_success(None, &mut data, Some(&mut bad_choices))
        .await
        .unwrap();
    assert_eq!(bad_choices_answer, Some(expected_bad_choices));
    assert_eq!(guard.fixture.calls(), 0);
    assert_eq!(guard.executor.load_calls(), 0);
    let records = guard.sink.records();
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|entry| entry.guardrail_status == GuardrailStatus::Success)
    );
    assert_eq!(records[0].guardrail_provider, None);
    assert!(has_bucket_key(
        &data,
        "metadata",
        "standard_logging_guardrail_information"
    ));
}

#[tokio::test]
async fn armor_apply_guardrail_records_verdicts() {
    let guard = armor(vec![(200, CLEAN), (200, BLOCKED)]).await;
    let mut data = BTreeMap::new();
    let inputs: GuardrailApiInputs = serde_json::from_str(r#"{"texts":["hello"]}"#).unwrap();
    let applied = guard
        .live
        .apply_guardrail(inputs.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(applied, inputs);
    let request_error = guard
        .live
        .apply_guardrail(inputs, &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap_err();
    let (request_status, request_detail) = blocked(request_error);
    assert_eq!(request_status, 400);
    let expected = text("Content blocked by Model Armor");
    assert_eq!(request_detail.get("error"), Some(&expected));
    let records = guard.sink.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].guardrail_status, GuardrailStatus::Success);
    assert_eq!(
        records[1].guardrail_status,
        GuardrailStatus::GuardrailFlagged
    );
    let provider = Some("model_armor");
    assert_eq!(records[0].guardrail_provider.as_deref(), provider);
    assert_eq!(records[1].guardrail_provider.as_deref(), provider);
    assert!(guard.fixture.path(0).ends_with(":sanitizeUserPrompt"));
    assert_eq!(guard.fixture.sent_text(0), "hello");
    assert_eq!(guard.fixture.sent_text(1), "hello");
}

#[tokio::test]
async fn armor_apply_guardrail_blocks_response_verdict() {
    let guard = armor(vec![(200, BLOCKED)]).await;
    let mut data = BTreeMap::new();
    let inputs: GuardrailApiInputs = serde_json::from_str(r#"{"texts":["hello"]}"#).unwrap();
    let response_error = guard
        .live
        .apply_guardrail(inputs, &mut data, GuardrailInputType::Response, None)
        .await
        .unwrap_err();
    let (response_status, response_detail) = blocked(response_error);
    assert_eq!(response_status, 400);
    let expected = text("Response blocked by Model Armor");
    assert_eq!(response_detail.get("error"), Some(&expected));
    let records = guard.sink.records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].guardrail_status,
        GuardrailStatus::GuardrailFlagged
    );
    assert_eq!(
        records[0].guardrail_provider.as_deref(),
        Some("model_armor")
    );
    assert!(guard.fixture.path(0).ends_with(":sanitizeModelResponse"));
    assert_eq!(guard.fixture.sent_text(0), "hello");
}

#[tokio::test]
async fn armor_unreadable_credentials_fail_every_scan_when_fail_closed() {
    let guard = armor_for(vec![], Some(MALFORMED_CREDENTIALS), vec!["token"], &[]).await;
    let mut first = prompt_data("hello");
    let first_error = guard
        .live
        .pre_call(&caller(), &mut first, "acompletion")
        .await
        .unwrap_err();
    assert_eq!(
        first_error,
        GuardrailFailure::Other("the Model Armor access token could not be resolved".to_owned())
    );
    let mut second = prompt_data("hello");
    let second_error = guard
        .live
        .pre_call(&caller(), &mut second, "acompletion")
        .await
        .unwrap_err();
    assert_eq!(
        second_error.to_string(),
        "the Model Armor access token could not be resolved"
    );
    assert_eq!(first.get("messages"), second.get("messages"));
    assert_eq!(guard.fixture.calls(), 0);
    assert_eq!(guard.executor.load_calls(), 0);
    assert!(guard.sink.records().is_empty());
}

#[tokio::test]
async fn armor_unreadable_credentials_pass_when_fail_open() {
    let guard = armor_for(
        vec![],
        Some(MALFORMED_CREDENTIALS),
        vec!["token"],
        &[("fail_on_error", GuardrailValue::Boolean(false))],
    )
    .await;
    let mut first = prompt_data("hello");
    let first_outcome = guard
        .live
        .pre_call(&caller(), &mut first, "acompletion")
        .await
        .unwrap();
    assert_eq!(first_outcome, PreCallOutcome::Data(first.clone()));
    let mut second = prompt_data("hello");
    let second_outcome = guard
        .live
        .pre_call(&caller(), &mut second, "acompletion")
        .await
        .unwrap();
    assert_eq!(second_outcome, PreCallOutcome::Data(second.clone()));
    assert_eq!(first.get("messages"), second.get("messages"));
    assert_eq!(guard.fixture.calls(), 0);
    assert_eq!(guard.executor.load_calls(), 0);
    assert_eq!(guard.sink.records().len(), 2);
}

#[tokio::test]
async fn armor_each_guardrail_keeps_its_own_token_source() {
    let fixture = serve(vec![(200, CLEAN), (200, CLEAN), (200, CLEAN)]).await;
    let params = config(&fixture.endpoint, Some(CREDENTIALS), &[]);
    let executor = Arc::new(FakeExecutor::scripted(vec!["token-a", "token-b"]));
    let mut settings = ports();
    let executor_port: Arc<dyn CredentialExecutor> = Arc::clone(&executor);
    settings.vertex.executor = executor_port;
    let (held, store) = runtime(settings);
    install(&held, "first", &params).await;
    install(&held, "second", &params).await;
    let classes = GuardrailClasses::new(held, store);
    let first = classes.live("first").await.unwrap();
    let second = classes.live("second").await.unwrap();
    let mut first_data = prompt_data("hello");
    let mut second_data = prompt_data("hello");
    first
        .pre_call(&caller(), &mut first_data, "acompletion")
        .await
        .unwrap();
    second
        .pre_call(&caller(), &mut second_data, "acompletion")
        .await
        .unwrap();
    first
        .pre_call(&caller(), &mut first_data, "acompletion")
        .await
        .unwrap();
    assert_eq!(executor.load_calls(), 2);
    assert_eq!(fixture.calls(), 3);
}

#[tokio::test]
async fn armor_stream_refuses_flagged_buffered_response() {
    let guard = armor(vec![(200, BLOCKED)]).await;
    let mut data = BTreeMap::new();
    let chunks = json_items(json_values(CHAT_STREAM));
    let output = stream_through(&guard.live, &mut data, chunks).await;
    assert_eq!(output.len(), 1);
    assert_eq!(stream_text(&output[0]), BLOCKED_SSE_FRAME);
    assert_eq!(
        text_at(&data, "metadata", "_model_armor_status"),
        Some("blocked")
    );
    assert_eq!(
        applied_names(&data, "metadata"),
        vec!["guard-armor".to_owned()]
    );
    assert_eq!(guard.fixture.calls(), 1);
    assert_eq!(guard.fixture.sent_text(0), "Hello world");
    assert_eq!(
        guard.fixture.path(0),
        "/v1/projects/project/locations/us-central1/templates/template:sanitizeModelResponse"
    );
}

#[tokio::test]
async fn armor_stream_passes_clean_chat_chunks() {
    let guard = armor(vec![(200, CLEAN)]).await;
    let mut data = BTreeMap::new();
    let chunks = json_items(json_values(CHAT_STREAM));
    let output = stream_through(&guard.live, &mut data, chunks.clone()).await;
    assert_eq!(output, chunks);
    assert_eq!(
        text_at(&data, "metadata", "_model_armor_status"),
        Some("success")
    );
    assert!(has_bucket_key(&data, "metadata", "_model_armor_response"));
    assert_eq!(
        applied_names(&data, "metadata"),
        vec!["guard-armor".to_owned()]
    );
    assert_eq!(guard.fixture.calls(), 1);
    assert_eq!(guard.fixture.sent_text(0), "Hello world");
}

#[tokio::test]
async fn armor_stream_rewrites_sanitized_chat_response() {
    let guard = armor_for(
        vec![(200, SANITIZED)],
        Some(CREDENTIALS),
        vec!["token"],
        &[("mask_response_content", GuardrailValue::Boolean(true))],
    )
    .await;
    let mut data = BTreeMap::new();
    let chunks = json_items(json_values(CHAT_STREAM));
    let output = stream_through(&guard.live, &mut data, chunks).await;
    assert_eq!(output.len(), 1);
    let body = stream_json(&output[0]);
    assert_eq!(at(body, "object"), Some(&text("chat.completion.chunk")));
    assert_eq!(at(body, "id"), Some(&text("chatcmpl-1")));
    assert_eq!(
        at(body, "created"),
        Some(&GuardrailValue::SignedInteger(1_700_000_000))
    );
    assert_eq!(at(body, "model"), Some(&text("gpt-4o")));
    assert!(matches!(at(body, "usage"), Some(GuardrailValue::Object(_))));
    let choices = array(at(body, "choices").unwrap());
    let choice = &choices[0];
    assert_eq!(at(choice, "index"), Some(&GuardrailValue::SignedInteger(0)));
    assert_eq!(at(choice, "finish_reason"), Some(&text("stop")));
    let delta = at(choice, "delta").unwrap();
    assert_eq!(at(delta, "content"), Some(&text("masked text")));
    assert_eq!(
        text_at(&data, "metadata", "_model_armor_status"),
        Some("success")
    );
    assert_eq!(guard.fixture.sent_text(0), "Hello world");
}

#[tokio::test]
async fn armor_stream_fails_closed_on_api_error() {
    let guard = armor(vec![(500, API_ERROR)]).await;
    let mut data = BTreeMap::new();
    let chunks = json_items(json_values(CHAT_STREAM));
    let output = stream_through(&guard.live, &mut data, chunks).await;
    assert_eq!(output.len(), 1);
    assert_eq!(stream_text(&output[0]), API_ERROR_FRAME);
    assert!(data.is_empty());
    assert_eq!(guard.fixture.calls(), 1);
}

#[tokio::test]
async fn armor_stream_fails_open_on_api_error() {
    let guard = armor_for(
        vec![(500, API_ERROR)],
        Some(CREDENTIALS),
        vec!["token"],
        &[("fail_on_error", GuardrailValue::Boolean(false))],
    )
    .await;
    let mut data = BTreeMap::new();
    let chunks = json_items(json_values(CHAT_STREAM));
    let output = stream_through(&guard.live, &mut data, chunks.clone()).await;
    assert_eq!(output, chunks);
    assert!(data.is_empty());
    assert_eq!(guard.fixture.calls(), 1);
}

#[tokio::test]
async fn armor_stream_relays_when_post_call_not_selected() {
    let guard = armor_for(
        vec![],
        Some(CREDENTIALS),
        vec!["token"],
        &[("mode", GuardrailValue::Array(vec![text("pre_call")]))],
    )
    .await;
    let mut data = object_from(r#"{"keep":true}"#);
    let original = data.clone();
    let chunks = json_items(json_values(CHAT_STREAM));
    let output = stream_through(&guard.live, &mut data, chunks.clone()).await;
    assert_eq!(output, chunks);
    assert_eq!(data, original);
    assert_eq!(guard.fixture.calls(), 0);
    assert_eq!(guard.executor.load_calls(), 0);
}

#[tokio::test]
async fn armor_stream_preserves_existing_applied_guardrails() {
    let guard = armor(vec![(200, CLEAN)]).await;
    let mut data = object_from(
        r#"{"litellm_metadata":{"applied_guardrails":["other","guard-armor"],"custom":true}}"#,
    );
    let chunks = json_items(json_values(CHAT_STREAM));
    let output = stream_through(&guard.live, &mut data, chunks.clone()).await;
    assert_eq!(output, chunks);
    assert!(!data.contains_key("metadata"));
    let bucket = &data["litellm_metadata"];
    assert_eq!(at(bucket, "custom"), Some(&GuardrailValue::Boolean(true)));
    assert_eq!(
        applied_names(&data, "litellm_metadata"),
        vec!["other".to_owned(), "guard-armor".to_owned()]
    );
    assert_eq!(
        text_at(&data, "litellm_metadata", "_model_armor_status"),
        Some("success")
    );
}

#[tokio::test]
async fn armor_stream_replaces_non_list_applied_guardrails() {
    let guard = armor(vec![(200, CLEAN)]).await;
    let mut data = object_from(r#"{"metadata":{"applied_guardrails":"bad","keep":1}}"#);
    let chunks = json_items(json_values(CHAT_STREAM));
    let output = stream_through(&guard.live, &mut data, chunks.clone()).await;
    assert_eq!(output, chunks);
    assert_eq!(
        applied_names(&data, "metadata"),
        vec!["guard-armor".to_owned()]
    );
    let bucket = &data["metadata"];
    assert_eq!(at(bucket, "keep"), Some(&GuardrailValue::SignedInteger(1)));
}

#[tokio::test]
async fn armor_stream_blocks_deidentify_match_without_mask_text() {
    let guard = armor_for(
        vec![(200, SANITIZED_EMPTY)],
        Some(CREDENTIALS),
        vec!["token"],
        &[("mask_response_content", GuardrailValue::Boolean(true))],
    )
    .await;
    let mut data = BTreeMap::new();
    let chunks = json_items(json_values(CHAT_STREAM));
    let output = stream_through(&guard.live, &mut data, chunks).await;
    assert_eq!(output.len(), 1);
    assert_eq!(stream_text(&output[0]), BLOCKED_SSE_FRAME);
    assert_eq!(
        text_at(&data, "metadata", "_model_armor_status"),
        Some("blocked")
    );
    assert_eq!(
        applied_names(&data, "metadata"),
        vec!["guard-armor".to_owned()]
    );
    assert_eq!(guard.fixture.sent_text(0), "Hello world");
}

#[tokio::test]
async fn armor_stream_relays_terminal_error_frame() {
    let guard = armor(vec![]).await;
    let mut data = BTreeMap::new();
    let input = vec![StreamItem::Bytes(TERMINAL_ERROR_SSE.as_bytes().to_vec())];
    let output = stream_through(&guard.live, &mut data, input.clone()).await;
    assert_eq!(output, input);
    assert!(data.is_empty());
    assert_eq!(guard.fixture.calls(), 0);
}

#[tokio::test]
async fn armor_stream_fails_closed_when_sse_cannot_be_assembled() {
    let guard = armor(vec![]).await;
    let mut data = BTreeMap::new();
    let input = vec![StreamItem::Bytes(OPAQUE_SSE.as_bytes().to_vec())];
    let output = stream_through(&guard.live, &mut data, input).await;
    assert_eq!(output.len(), 1);
    assert_eq!(
        stream_text(&output[0]),
        "data: {\"error\":{\"code\":\"500\",\"message\":\"guard-armor: streamed response could not be assembled for scanning, blocking it\"}}\n\n"
    );
    assert_eq!(
        applied_names(&data, "metadata"),
        vec!["guard-armor".to_owned()]
    );
    assert_eq!(text_at(&data, "metadata", "_model_armor_status"), None);
    assert_eq!(guard.fixture.calls(), 0);
}

#[tokio::test]
async fn armor_stream_blocks_responses_output_after_scanning_tools() {
    let guard = armor(vec![(200, BLOCKED)]).await;
    let mut data = BTreeMap::new();
    let chunks = json_items(json_values(RESPONSES_STREAM));
    let output = stream_through(&guard.live, &mut data, chunks).await;
    assert_eq!(output.len(), 1);
    let event = stream_json(&output[0]);
    assert_eq!(at(event, "type"), Some(&text("error")));
    assert_eq!(
        at(event, "sequence_number"),
        Some(&GuardrailValue::SignedInteger(0))
    );
    let detail = at(event, "error").unwrap();
    assert_eq!(at(detail, "type"), Some(&text("guardrail_error")));
    assert_eq!(at(detail, "code"), Some(&text("400")));
    assert_eq!(
        at(detail, "message"),
        Some(&text("Streaming response blocked by Model Armor"))
    );
    assert_eq!(at(detail, "param"), Some(&GuardrailValue::Null));
    assert_responses_scan(&guard.fixture.sent_text(0));
    assert_eq!(
        text_at(&data, "metadata", "_model_armor_status"),
        Some("blocked")
    );
    assert_eq!(
        applied_names(&data, "metadata"),
        vec!["guard-armor".to_owned()]
    );
    assert_eq!(guard.fixture.calls(), 1);
    assert!(guard.fixture.path(0).ends_with(":sanitizeModelResponse"));
}

#[tokio::test]
async fn armor_stream_blocks_anthropic_response() {
    let guard = armor(vec![(200, BLOCKED)]).await;
    let mut data = BTreeMap::new();
    let input = vec![StreamItem::Bytes(ANTHROPIC_SSE.as_bytes().to_vec())];
    let output = stream_through(&guard.live, &mut data, input).await;
    assert_eq!(output.len(), 1);
    assert_eq!(stream_text(&output[0]), ANTHROPIC_BLOCKED_FRAME);
    assert_eq!(
        text_at(&data, "metadata", "_model_armor_status"),
        Some("blocked")
    );
    assert_eq!(
        applied_names(&data, "metadata"),
        vec!["guard-armor".to_owned()]
    );
    assert_eq!(guard.fixture.calls(), 1);
    assert_eq!(guard.fixture.sent_text(0), "Hello");
    assert_eq!(
        guard.fixture.path(0),
        "/v1/projects/project/locations/us-central1/templates/template:sanitizeModelResponse"
    );
}

#[tokio::test]
async fn armor_stream_sanitizes_anthropic_response() {
    let guard = armor_for(
        vec![(200, SANITIZED)],
        Some(CREDENTIALS),
        vec!["token"],
        &[("mask_response_content", GuardrailValue::Boolean(true))],
    )
    .await;
    let mut data = BTreeMap::new();
    let input = vec![StreamItem::Bytes(ANTHROPIC_SSE.as_bytes().to_vec())];
    let output = stream_through(&guard.live, &mut data, input).await;
    assert_eq!(output.len(), 6);
    let joined = joined_text(&output);
    assert!(joined.contains("event: message_start"));
    assert!(joined.contains("event: content_block_delta"));
    assert!(joined.contains("\"id\": \"msg_1\""));
    assert!(joined.contains("\"model\": \"claude-3\""));
    assert!(joined.contains("\"masked text\""));
    assert_eq!(
        text_at(&data, "metadata", "_model_armor_status"),
        Some("success")
    );
    assert_eq!(guard.fixture.calls(), 1);
    assert_eq!(guard.fixture.sent_text(0), "Hello");
}
