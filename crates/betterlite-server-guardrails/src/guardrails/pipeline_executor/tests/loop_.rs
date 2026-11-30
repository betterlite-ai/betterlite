use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::pipeline::{PipelineAction, PipelineMode, StepOutcome};
use rstest::rstest;

use super::support::{
    FakeOwnHooks, FakeUnifiedHooks, Harness, PostScript, PreScript, execute, guardrail, object,
    step, text,
};
use crate::guardrails::pipeline_executor::data::RECORDS_KEY;
use crate::guardrails::pipeline_executor::executor::rounded_duration;

fn messages() -> RequestData {
    RequestData::from([("messages".to_owned(), GuardrailValue::Array(Vec::new()))])
}

#[tokio::test]
async fn loop_runs_steps_in_order_and_allows_after_the_last() {
    let harness = Harness::new(
        vec![guardrail("first", false), guardrail("second", false)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let mut steps = [step("first"), step("second")];
    steps[0].on_pass = PipelineAction::Next;
    let mut data = messages();
    let result = execute(&harness, &steps, PipelineMode::PreCall, &mut data, None)
        .await
        .unwrap();
    assert_eq!(result.terminal_action, PipelineAction::Allow);
    let names: Vec<&str> = result
        .step_results
        .iter()
        .map(|entry| entry.guardrail_name.as_str())
        .collect();
    assert_eq!(names, ["first", "second"]);
    assert_eq!(result.step_results[0].outcome, StepOutcome::Pass);
    assert_eq!(result.step_results[0].action_taken, PipelineAction::Next);
    assert_eq!(result.step_results[1].action_taken, PipelineAction::Allow);
    let calls = harness.own.pre_calls.lock().unwrap();
    let called: Vec<&str> = calls.iter().map(|call| call.name.as_str()).collect();
    assert_eq!(called, ["first", "second"]);
    drop(calls);
    assert!(
        result
            .step_results
            .iter()
            .all(|step_result| step_result.duration_seconds.is_some())
    );
}

#[tokio::test]
async fn loop_allow_stops_before_the_next_step() {
    let harness = Harness::new(
        vec![guardrail("first", false), guardrail("second", false)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let steps = [step("first"), step("second")];
    let mut data = messages();
    let result = execute(&harness, &steps, PipelineMode::PreCall, &mut data, None)
        .await
        .unwrap();
    assert_eq!(result.terminal_action, PipelineAction::Allow);
    assert_eq!(result.step_results.len(), 1);
    assert_eq!(harness.own.pre_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn loop_block_stops_with_the_detail_and_the_failure() {
    let harness = Harness::new(
        vec![guardrail("first", false), guardrail("second", false)],
        FakeOwnHooks::with_pre(
            PreScript::Failure(Box::new(GuardrailFailure::Http {
                status: 400,
                detail: "denied".to_owned(),
            })),
            PostScript::Nothing,
        ),
        FakeUnifiedHooks::default(),
    );
    let steps = [step("first"), step("second")];
    let mut data = messages();
    let result = execute(&harness, &steps, PipelineMode::PreCall, &mut data, None)
        .await
        .unwrap();
    assert_eq!(result.terminal_action, PipelineAction::Block);
    assert_eq!(result.step_results.len(), 1);
    assert_eq!(result.step_results[0].outcome, StepOutcome::Fail);
    assert_eq!(
        result.step_results[0].error_detail.as_deref(),
        Some("denied")
    );
    assert_eq!(result.error_message.as_deref(), Some("denied"));
    assert_eq!(result.modify_response_message, None);
    let kept = result.original_exception.unwrap();
    assert_eq!(kept.to_string(), "denied");
    assert_eq!(harness.own.pre_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn loop_block_returns_the_working_data_when_a_step_changed_it() {
    let harness = Harness::new(
        vec![guardrail("first", false), guardrail("second", false)],
        FakeOwnHooks::with_pre(PreScript::ReturnData, PostScript::Nothing),
        FakeUnifiedHooks::default(),
    );
    let mut first = step("first");
    first.on_pass = PipelineAction::Next;
    first.pass_data = true;
    let mut second = step("second");
    second.on_pass = PipelineAction::Block;
    let steps = [first, second];
    let mut data = messages();
    let result = execute(&harness, &steps, PipelineMode::PreCall, &mut data, None)
        .await
        .unwrap();
    assert_eq!(result.terminal_action, PipelineAction::Block);
    let Some(JsonValue::Object(modified)) = result.modified_data else {
        panic!("the block result carries the working data");
    };
    assert_eq!(modified.get("hook_data"), Some(&JsonValue::Bool(true)));
}

#[rstest]
#[case::message(Some("custom"), "custom")]
#[case::empty_message(Some(""), "denied")]
#[case::no_message(None, "denied")]
#[tokio::test]
async fn loop_modify_response_message_falls_back_to_the_detail(
    #[case] message: Option<&str>,
    #[case] expected: &str,
) {
    let harness = Harness::new(
        vec![guardrail("first", false)],
        FakeOwnHooks::with_pre(
            PreScript::Failure(Box::new(GuardrailFailure::Http {
                status: 400,
                detail: "denied".to_owned(),
            })),
            PostScript::Nothing,
        ),
        FakeUnifiedHooks::default(),
    );
    let mut first = step("first");
    first.on_fail = PipelineAction::ModifyResponse;
    first.modify_response_message = message.map(str::to_owned);
    let steps = [first];
    let mut data = messages();
    let result = execute(&harness, &steps, PipelineMode::PreCall, &mut data, None)
        .await
        .unwrap();
    assert_eq!(result.terminal_action, PipelineAction::ModifyResponse);
    assert_eq!(result.modify_response_message.as_deref(), Some(expected));
    assert_eq!(result.error_message, None);
    assert!(result.original_exception.is_none());
}

#[rstest]
#[case::falls_back_to_on_fail(None, PipelineAction::Block, 1)]
#[case::uses_on_error(Some(PipelineAction::Next), PipelineAction::Allow, 2)]
#[tokio::test]
async fn loop_error_routing_uses_on_error_or_on_fail(
    #[case] on_error: Option<PipelineAction>,
    #[case] terminal: PipelineAction,
    #[case] steps_run: usize,
) {
    let harness = Harness::new(
        vec![guardrail("present", false)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let mut absent = step("absent");
    absent.on_error = on_error;
    let steps = [absent, step("present")];
    let mut data = messages();
    let result = execute(&harness, &steps, PipelineMode::PreCall, &mut data, None)
        .await
        .unwrap();
    assert_eq!(result.terminal_action, terminal);
    assert_eq!(result.step_results.len(), steps_run);
    assert_eq!(result.step_results[0].outcome, StepOutcome::Error);
    assert_eq!(
        result.step_results[0].error_detail.as_deref(),
        Some("Guardrail 'absent' not found")
    );
}

#[tokio::test]
async fn loop_empty_steps_allow_with_no_results() {
    let harness = Harness::new(
        Vec::new(),
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let mut data = messages();
    let result = execute(&harness, &[], PipelineMode::PreCall, &mut data, None)
        .await
        .unwrap();
    assert_eq!(result.terminal_action, PipelineAction::Allow);
    assert!(result.step_results.is_empty());
    assert_eq!(result.modified_data, None);
    assert_eq!(data, messages());
}

#[tokio::test]
async fn loop_pass_data_merges_into_the_next_step() {
    let harness = Harness::new(
        vec![guardrail("first", false), guardrail("second", false)],
        FakeOwnHooks::with_pre(PreScript::ReturnData, PostScript::Nothing),
        FakeUnifiedHooks::default(),
    );
    let mut first = step("first");
    first.on_pass = PipelineAction::Next;
    first.pass_data = true;
    let steps = [first, step("second")];
    let mut data = messages();
    execute(&harness, &steps, PipelineMode::PreCall, &mut data, None)
        .await
        .unwrap();
    let calls = harness.own.pre_calls.lock().unwrap();
    assert_eq!(
        calls[1].data.get("hook_data"),
        Some(&GuardrailValue::Boolean(true))
    );
}

// LiteLLM's step result shares its metadata map with the working data, so the next step's override lands in the step recorded before it; betterlite records a snapshot.
#[tokio::test]
async fn loop_step_results_do_not_share_the_working_metadata() {
    let harness = Harness::new(
        vec![guardrail("first", false), guardrail("second", false)],
        FakeOwnHooks::with_pre(PreScript::ReturnData, PostScript::Nothing),
        FakeUnifiedHooks::default(),
    );
    let mut first = step("first");
    first.on_pass = PipelineAction::Next;
    first.pass_data = true;
    let steps = [first, step("second")];
    let mut data = messages();
    let result = execute(&harness, &steps, PipelineMode::PreCall, &mut data, None)
        .await
        .unwrap();
    let Some(JsonValue::Object(modified)) = &result.step_results[0].modified_data else {
        panic!("the first step's returned data");
    };
    let Some(JsonValue::Object(metadata)) = modified.get("metadata") else {
        panic!("the first step's metadata");
    };
    assert_eq!(
        metadata.get("guardrails"),
        Some(&JsonValue::Array(vec![JsonValue::String(
            "first".to_owned()
        )]))
    );
}

#[tokio::test]
async fn loop_a_pre_call_step_does_not_merge_without_pass_data() {
    let harness = Harness::new(
        vec![guardrail("first", false), guardrail("second", false)],
        FakeOwnHooks::with_pre(PreScript::ReturnData, PostScript::Nothing),
        FakeUnifiedHooks::default(),
    );
    let mut first = step("first");
    first.on_pass = PipelineAction::Next;
    let steps = [first, step("second")];
    let mut data = messages();
    execute(&harness, &steps, PipelineMode::PreCall, &mut data, None)
        .await
        .unwrap();
    let calls = harness.own.pre_calls.lock().unwrap();
    assert_eq!(calls[1].data.get("hook_data"), None);
}

#[tokio::test]
async fn loop_post_call_replacements_chain_without_pass_data() {
    let harness = Harness::new(
        vec![guardrail("first", false), guardrail("second", false)],
        FakeOwnHooks::with_pre(
            PreScript::Unchanged,
            PostScript::Replace(GuardrailValue::Text("new".to_owned())),
        ),
        FakeUnifiedHooks::default(),
    );
    let mut data = messages();
    data.insert("response".to_owned(), text("old"));
    let mut first = step("first");
    first.on_pass = PipelineAction::Next;
    let steps = [first, step("second")];
    let result = execute(&harness, &steps, PipelineMode::PostCall, &mut data, None)
        .await
        .unwrap();
    assert_eq!(result.terminal_action, PipelineAction::Allow);
    let calls = harness.own.post_calls.lock().unwrap();
    assert_eq!(calls[0].response, Some(text("old")));
    assert_eq!(calls[1].response, Some(text("new")));
}

#[tokio::test]
async fn loop_keeps_appends_to_an_existing_record_list_on_allow() {
    let harness = Harness::new(
        vec![guardrail("first", false)],
        FakeOwnHooks::with_pre(PreScript::Unchanged, PostScript::AppendRecord),
        FakeUnifiedHooks::default(),
    );
    let mut data = messages();
    data.insert(
        "metadata".to_owned(),
        object(vec![(
            RECORDS_KEY,
            GuardrailValue::Array(vec![text("before")]),
        )]),
    );
    let steps = [step("first")];
    let result = execute(&harness, &steps, PipelineMode::PostCall, &mut data, None)
        .await
        .unwrap();
    let GuardrailValue::Object(metadata) = &data["metadata"] else {
        panic!("the request metadata");
    };
    assert_eq!(
        metadata.get(RECORDS_KEY),
        Some(&GuardrailValue::Array(vec![
            text("before"),
            text("from_hook")
        ]))
    );
    assert_eq!(result.modified_data, None);
}

#[tokio::test]
async fn loop_keeps_a_new_record_list_out_of_the_request() {
    let harness = Harness::new(
        vec![guardrail("first", false)],
        FakeOwnHooks::with_pre(PreScript::Unchanged, PostScript::AppendRecord),
        FakeUnifiedHooks::default(),
    );
    let mut data = messages();
    let steps = [step("first")];
    let result = execute(&harness, &steps, PipelineMode::PostCall, &mut data, None)
        .await
        .unwrap();
    assert_eq!(data.get("metadata"), None);
    let Some(JsonValue::Object(modified)) = result.modified_data else {
        panic!("the allow result carries the new list");
    };
    let Some(JsonValue::Object(metadata)) = modified.get("metadata") else {
        panic!("the working metadata");
    };
    assert_eq!(
        metadata.get(RECORDS_KEY),
        Some(&JsonValue::Array(vec![JsonValue::String(
            "from_hook".to_owned()
        )]))
    );
}

#[test]
fn loop_rounds_the_duration_to_four_places() {
    assert!((rounded_duration(0.123_456_f64) - 0.1235_f64).abs() < f64::EPSILON);
    assert!((rounded_duration(0.00001_f64) - 0.0_f64).abs() < f64::EPSILON);
    assert!((rounded_duration(1.99999_f64) - 2.0_f64).abs() < f64::EPSILON);
    assert!(rounded_duration(f64::INFINITY).is_infinite());
    assert!(rounded_duration(f64::NAN).is_nan());
}
