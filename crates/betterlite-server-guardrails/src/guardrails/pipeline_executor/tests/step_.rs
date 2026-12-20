use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::NamedGuardrail as _;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::{GuardrailFailure, ModifyResponseFailure};
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_deployment::markers::PRE_CALL_EXECUTED_KEY;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::streaming_rewrite::callback::StepCallback as _;
use betterlite_policy::pipeline::StepOutcome;

use super::support::{
    FakeFlag, FakeGuardrail, FakeOwnHooks, FakeTranslation, FakeUnifiedHooks, Harness, PostScript,
    PreScript, guardrail, object, scoped_guardrail, step, text,
};
use crate::guardrails::pipeline_executor::data::RECORDS_KEY;
use crate::guardrails::pipeline_executor::error::PipelineExecError;
use crate::guardrails::pipeline_executor::hooks::{PipelineGuardrail as _, StepGuardrail};
use crate::guardrails::pipeline_executor::step::run_step;

fn metadata(data: &RequestData) -> &BTreeMap<String, GuardrailValue> {
    let Some(GuardrailValue::Object(fields)) = data.get("metadata") else {
        panic!("the data has no metadata object");
    };
    fields
}

fn http(status: u16, detail: &str) -> GuardrailFailure {
    GuardrailFailure::Http {
        status,
        detail: detail.to_owned(),
    }
}

fn messages(value: &str) -> RequestData {
    RequestData::from([("messages".to_owned(), text(value))])
}

#[tokio::test]
async fn step_missing_guardrail_is_an_error_with_the_detail() {
    let harness = Harness::new(
        Vec::new(),
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let step = step("absent");
    let mut working = messages("live");
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Error);
    assert_eq!(
        answer.error_detail.as_deref(),
        Some("Guardrail 'absent' not found")
    );
    assert_eq!(answer.modified_data, None);
    assert!(answer.failure.is_none());
}

#[tokio::test]
async fn step_pre_call_runs_the_own_hook_with_the_step_override() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert_eq!(answer.modified_data, None);
    let calls = harness.own.pre_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "pii");
    assert_eq!(calls[0].call_type, "completion");
    assert_eq!(
        metadata(&calls[0].data).get("guardrails"),
        Some(&GuardrailValue::Array(vec![text("pii")]))
    );
    assert_eq!(
        metadata(&working).get(PRE_CALL_EXECUTED_KEY),
        Some(&GuardrailValue::Array(vec![text("tok:pii")]))
    );
}

#[tokio::test]
async fn step_pre_call_marks_the_returned_map_too() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(PreScript::ReturnData, PostScript::Nothing),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    let returned = answer.modified_data.unwrap();
    assert_eq!(
        returned.get("hook_data"),
        Some(&GuardrailValue::Boolean(true))
    );
    assert_eq!(
        metadata(&returned).get(PRE_CALL_EXECUTED_KEY),
        Some(&GuardrailValue::Array(vec![text("tok:pii")]))
    );
}

#[tokio::test]
async fn step_pre_call_uses_the_unified_hook_for_a_unified_guardrail() {
    let harness = Harness::new(
        vec![scoped_guardrail("pii", true)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert_eq!(answer.modified_data, Some(working.clone()));
    assert!(harness.own.pre_calls.lock().unwrap().is_empty());
    let calls = harness.unified.pre_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].guardrail.as_deref(), Some("pii"));
    assert_eq!(
        calls[0].skip_flags,
        Some(GuardrailSkipFlags {
            skip_system_message: Some(true),
            skip_tool_message: None,
            scan_only_tool_results: None,
        })
    );
    assert_eq!(
        calls[0].call_type,
        HookCallType::Known(CallType::Completion)
    );
    assert!(!calls[0].logging);
    assert_eq!(calls[0].data.get("messages"), Some(&text("live")));
    drop(calls);
    assert!(working.contains_key("unified_pre"));
}

#[tokio::test]
async fn step_pre_call_uses_the_own_hook_when_chunks_are_set() {
    let harness = Harness::new(
        vec![guardrail("pii", true)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let mut chunks = vec![StreamItem::Json(text("frame"))];
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, Some(&mut chunks), &setup)
        .await
        .unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert!(harness.unified.pre_calls.lock().unwrap().is_empty());
    assert_eq!(harness.own.pre_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn step_pre_call_unknown_call_type_skips_the_unified_hook() {
    let mut harness = Harness::new(
        vec![guardrail("pii", true)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    harness.call_type = "not_a_call_type".to_owned();
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert_eq!(answer.modified_data, Some(working.clone()));
    assert!(harness.unified.pre_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn step_post_call_unified_hook_sees_the_response_and_replaces_it() {
    let harness = Harness::new(
        vec![guardrail("pii", true)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::with_answers(None, None, Some(text("new"))),
    );
    let step = step("pii");
    let mut working = messages("live");
    working.insert("response".to_owned(), text("old"));
    let setup = harness.setup("post_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert_eq!(
        answer.modified_data,
        Some(RequestData::from([("response".to_owned(), text("new"))]))
    );
    let calls = harness.unified.post_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].guardrail.as_deref(), Some("pii"));
    assert_eq!(calls[0].body, text("old"));
    assert_eq!(calls[0].data.get("messages"), Some(&text("live")));
}

#[tokio::test]
async fn step_post_call_raw_snapshot_passes_no_guardrail_to_the_unified_hook() {
    let mut fake = FakeGuardrail::new("pii", true);
    fake.flags.insert(FakeFlag::ScanRaw);
    let harness = Harness::new(
        vec![Arc::new(fake)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let mut working = messages("live");
    working.insert("response".to_owned(), text("old"));
    let snapshot = messages("raw");
    let step = step("pii");
    let setup = harness.setup("post_call", Some(&snapshot), None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert_eq!(answer.modified_data, None);
    let calls = harness.unified.post_calls.lock().unwrap();
    assert_eq!(calls[0].guardrail, None);
    assert_eq!(calls[0].body, text("old"));
    assert_eq!(calls[0].data.get("messages"), Some(&text("live")));
}

#[tokio::test]
async fn step_post_call_own_hook_in_place_change_reaches_the_data() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(
            PreScript::Unchanged,
            PostScript::MutateResponse(text("changed")),
        ),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    working.insert("response".to_owned(), text("old"));
    let setup = harness.setup("post_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert_eq!(answer.modified_data, None);
    assert_eq!(working.get("response"), Some(&text("changed")));
    let calls = harness.own.post_calls.lock().unwrap();
    assert_eq!(calls[0].name, "pii");
    assert_eq!(calls[0].response, Some(text("old")));
    assert_eq!(calls[0].data.get("messages"), Some(&text("live")));
    drop(calls);
}

#[tokio::test]
async fn step_post_call_replacement_becomes_the_response_data() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(PreScript::Unchanged, PostScript::Replace(text("new"))),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    working.insert("response".to_owned(), text("old"));
    let setup = harness.setup("post_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(
        answer.modified_data,
        Some(RequestData::from([("response".to_owned(), text("new"))]))
    );
}

#[tokio::test]
async fn step_post_call_failure_is_classified_like_a_pre_call_one() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(
            PreScript::Unchanged,
            PostScript::Failure(Box::new(http(400, "denied"))),
        ),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    working.insert("response".to_owned(), text("old"));
    let setup = harness.setup("post_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Fail);
    assert_eq!(answer.error_detail.as_deref(), Some("denied"));
    assert!(answer.failure.is_some());
}

#[tokio::test]
async fn step_http_400_is_a_fail_with_the_detail_and_the_failure() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(
            PreScript::Failure(Box::new(http(400, "denied"))),
            PostScript::Nothing,
        ),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Fail);
    assert_eq!(answer.error_detail.as_deref(), Some("denied"));
    assert_eq!(answer.modified_data, None);
    assert!(matches!(
        answer.failure,
        Some(GuardrailFailure::Http { status: 400, .. })
    ));
}

#[tokio::test]
async fn step_http_500_is_an_error_with_the_status_text() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(
            PreScript::Failure(Box::new(http(500, "boom"))),
            PostScript::Nothing,
        ),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Error);
    assert_eq!(answer.error_detail.as_deref(), Some("500: boom"));
    assert!(answer.failure.is_some());
}

#[tokio::test]
async fn step_modify_response_failure_is_a_fail_with_its_message() {
    let failure = GuardrailFailure::ModifyResponse(Box::new(ModifyResponseFailure {
        message: "blocked".to_owned(),
        model: "test".to_owned(),
        request_data: BTreeMap::new(),
        guardrail_name: None,
        detection_info: BTreeMap::new(),
        original_response: None,
    }));
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(PreScript::Failure(Box::new(failure)), PostScript::Nothing),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Fail);
    assert_eq!(answer.error_detail.as_deref(), Some("blocked"));
}

#[tokio::test]
async fn step_other_failure_is_an_error_with_its_text() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(
            PreScript::Failure(Box::new(GuardrailFailure::Other("boom".to_owned()))),
            PostScript::Nothing,
        ),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Error);
    assert_eq!(answer.error_detail.as_deref(), Some("boom"));
}

#[tokio::test]
async fn step_unexpected_failure_text_keeps_an_empty_http_status() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(
            PreScript::Failure(Box::new(http(500, ""))),
            PostScript::Nothing,
        ),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.error_detail.as_deref(), Some("500: "));
}

#[tokio::test]
async fn step_unsupported_mode_is_an_error() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("during_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Error);
    assert_eq!(
        answer.error_detail.as_deref(),
        Some("Unsupported pipeline mode: during_call")
    );
    assert!(harness.own.pre_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn step_scan_raw_request_drops_the_returned_data() {
    let mut fake = FakeGuardrail::new("pii", false);
    fake.flags.insert(FakeFlag::ScanRaw);
    let harness = Harness::new(
        vec![Arc::new(fake)],
        FakeOwnHooks::with_pre(PreScript::ReturnData, PostScript::Nothing),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let snapshot = messages("raw");
    let setup = harness.setup("pre_call", Some(&snapshot), None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert_eq!(answer.modified_data, None);
    let calls = harness.own.pre_calls.lock().unwrap();
    assert_eq!(calls[0].data.get("messages"), Some(&text("raw")));
    assert_eq!(
        metadata(&calls[0].data).get("guardrails"),
        Some(&GuardrailValue::Array(vec![text("pii")]))
    );
}

#[tokio::test]
async fn step_finally_appends_the_payload_records_to_the_data() {
    let mut fake = FakeGuardrail::new("pii", false);
    fake.flags.insert(FakeFlag::ScanRaw);
    let harness = Harness::new(
        vec![Arc::new(fake)],
        FakeOwnHooks::with_pre(PreScript::AppendRecord, PostScript::Nothing),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let snapshot = messages("raw");
    let setup = harness.setup("pre_call", Some(&snapshot), None::<&FakeTranslation>);
    run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(
        metadata(&working).get(RECORDS_KEY),
        Some(&GuardrailValue::Array(vec![text("from_hook")]))
    );
}

#[tokio::test]
async fn step_metadata_not_an_object_is_an_executor_error() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    working.insert("metadata".to_owned(), text("not an object"));
    let setup = harness.setup("pre_call", None, None::<&FakeTranslation>);
    let error = run_step(&step, &mut working, None, &setup)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, PipelineExecError::MetadataNotObject));
}

#[test]
fn step_guardrail_forwards_the_flag_contract() {
    let own = FakeOwnHooks::default();
    let plain = FakeGuardrail::new("pii", false);
    let plain_step = StepGuardrail {
        handle: &plain,
        own_hooks: &own,
        name: "pii",
    };
    assert_eq!(plain_step.guardrail_name(), Some("pii"));
    assert!(plain.live_callback().is_none());
    assert!(!plain_step.messages_cover_full_request());
    assert!(!plain_step.records_own_information());
    let mut marked = FakeGuardrail::new("pii", false);
    marked.flags.insert(FakeFlag::CoversFull);
    marked.flags.insert(FakeFlag::RecordsOwn);
    let marked_step = StepGuardrail {
        handle: &marked,
        own_hooks: &own,
        name: "pii",
    };
    assert!(marked_step.messages_cover_full_request());
    assert!(marked_step.records_own_information());
}

#[tokio::test]
async fn step_guardrail_forwards_apply_guardrail_to_its_handle() {
    let own = FakeOwnHooks::default();
    let plain = FakeGuardrail::new("pii", false);
    let callback = StepGuardrail {
        handle: &plain,
        own_hooks: &own,
        name: "pii",
    };
    let mut request_data = RequestData::new();
    let inputs = GuardrailApiInputs {
        texts: Some(vec!["hello".to_owned()]),
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: None,
        stream_holdback_chars: None,
    };
    let returned = callback
        .apply_guardrail(
            inputs.clone(),
            &mut request_data,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();
    assert_eq!(returned, inputs);
}

#[tokio::test]
async fn step_post_call_hook_cannot_add_a_response_that_was_absent() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(
            PreScript::Unchanged,
            PostScript::MutateResponse(text("changed")),
        ),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let setup = harness.setup("post_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, None, &setup).await.unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert_eq!(answer.modified_data, None);
    assert_eq!(working.get("response"), None);
}

#[tokio::test]
async fn step_post_call_unified_reads_the_logging_call_type() {
    let harness = Harness::new(
        vec![guardrail("pii", true)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    working.insert("response".to_owned(), text("old"));
    working.insert(
        "litellm_logging_obj".to_owned(),
        object(vec![("call_type", text("completion"))]),
    );
    let setup = harness.setup("post_call", None, None::<&FakeTranslation>);
    run_step(&step, &mut working, None, &setup).await.unwrap();
    let calls = harness.unified.post_calls.lock().unwrap();
    assert!(calls[0].logging);
    assert_eq!(calls[0].logging_call_type, Some(CallType::Completion));
    drop(calls);
}
