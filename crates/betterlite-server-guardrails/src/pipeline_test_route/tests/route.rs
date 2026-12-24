use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_policy::pipeline::json_value::JsonValue;
use rstest::rstest;
use serde::Deserialize;

use super::support::{Installed, call, state};
use crate::guardrails::catalog_apply::body::BodyError;
use crate::guardrails::pipeline_executor::tests::support::{
    FakeOwnHooks, FakeUnifiedHooks, Harness, PostScript, PreScript, guardrail, text,
};
use crate::pipeline_test_route::error::{PipelineTestError, ValidationFailure};
use crate::pipeline_test_route::request::decode_pipeline_test_request;
use crate::pipeline_test_route::router::PipelineTestState;

const VALID_BODY: &str = r#"{"pipeline":{"mode":"pre_call","steps":[{"guardrail":"pii"}]},"test_messages":[{"role":"user","content":"hello"}]}"#;

#[derive(Debug, Deserialize)]
struct ResultReply {
    terminal_action: String,
    step_results: Vec<StepReply>,
    modified_data: Option<JsonValue>,
    error_message: Option<String>,
    modify_response_message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StepReply {
    guardrail_name: String,
    outcome: String,
    action_taken: String,
    modified_data: Option<JsonValue>,
    error_detail: Option<String>,
    duration_seconds: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct DetailReply {
    detail: String,
}

#[derive(Debug, Deserialize)]
struct ValidationReply {
    detail: Vec<IssueReply>,
}

#[derive(Debug, Deserialize)]
struct IssueReply {
    #[serde(rename = "type")]
    issue_type: String,
}

fn harness(names: &[(&str, bool)]) -> Harness {
    Harness::new(
        names
            .iter()
            .map(|entry| guardrail(entry.0, entry.1))
            .collect(),
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    )
}

fn pipeline_body(pipeline: &str) -> String {
    format!(r#"{{"pipeline":{pipeline},"test_messages":[{{"role":"user","content":"hello"}}]}}"#)
}

#[test]
fn decode_accepts_the_declared_shape() {
    decode_pipeline_test_request(VALID_BODY.as_bytes()).unwrap();
    let extra = r#"{"pipeline":{},"test_messages":[],"extra":true}"#;
    decode_pipeline_test_request(extra.as_bytes()).unwrap();
}

#[rstest]
#[case::missing_pipeline(r#"{"test_messages":[]}"#)]
#[case::missing_messages(r#"{"pipeline":{}}"#)]
#[case::pipeline_not_an_object(r#"{"pipeline":[],"test_messages":[]}"#)]
#[case::message_not_an_object(r#"{"pipeline":{},"test_messages":["hello"]}"#)]
#[case::message_value_not_a_string(r#"{"pipeline":{},"test_messages":[{"role":1}]}"#)]
#[case::invalid_json("{")]
#[case::trailing_data(r#"{"pipeline":{},"test_messages":[]}{}"#)]
#[case::empty_body("")]
#[case::null_body("null")]
fn decode_rejects_a_bad_body(#[case] body: &str) {
    assert!(matches!(
        decode_pipeline_test_request(body.as_bytes()).unwrap_err(),
        PipelineTestError::Validation(_)
    ));
}

#[tokio::test]
async fn route_reports_the_execution_result() {
    let harness = harness(&[("pii", false)]);
    let reply = call(state(&harness), &harness.caller, VALID_BODY).await;
    assert_eq!(reply.status, StatusCode::OK);
    let result: ResultReply = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(result.terminal_action, "allow");
    assert_eq!(result.step_results.len(), 1);
    let step = &result.step_results[0];
    assert_eq!(step.guardrail_name, "pii");
    assert_eq!(step.outcome, "pass");
    assert_eq!(step.action_taken, "allow");
    assert!(step.modified_data.is_none());
    assert_eq!(step.error_detail, None);
    assert!(step.duration_seconds.is_some());
    let restored = serde_json::from_str::<JsonValue>(
        r#"{"messages":[{"role":"user","content":"hello"}],"model":"test","metadata":{"_pre_call_executed_guardrails":["tok:pii"]}}"#,
    )
    .unwrap();
    assert_eq!(result.modified_data, Some(restored));
    assert_eq!(result.error_message, None);
    assert_eq!(result.modify_response_message, None);
    assert!(!reply.body.contains("original_exception"));
}

#[tokio::test]
async fn route_reports_a_missing_guardrail_as_an_error_step() {
    let harness = harness(&[]);
    let body = pipeline_body(r#"{"mode":"pre_call","steps":[{"guardrail":"absent"}]}"#);
    let reply = call(state(&harness), &harness.caller, &body).await;
    assert_eq!(reply.status, StatusCode::OK);
    let result: ResultReply = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(result.terminal_action, "block");
    assert_eq!(result.step_results[0].outcome, "error");
    assert_eq!(result.step_results[0].action_taken, "block");
    assert_eq!(
        result.step_results[0].error_detail.as_deref(),
        Some("Guardrail 'absent' not found")
    );
    assert_eq!(
        result.error_message.as_deref(),
        Some("Guardrail 'absent' not found")
    );
}

#[rstest]
#[case::bad_mode(
    r#"{"mode":"during_call","steps":[{"guardrail":"pii"}]}"#,
    "Invalid pipeline: Invalid mode 'during_call'"
)]
#[case::no_steps(
    r#"{"mode":"pre_call","steps":[]}"#,
    "Invalid pipeline: List should have at least 1 item after validation, not 0"
)]
#[tokio::test]
async fn route_answers_400_for_an_invalid_pipeline(#[case] pipeline: &str, #[case] detail: &str) {
    let harness = harness(&[("pii", false)]);
    let body = pipeline_body(pipeline);
    let reply = call(state(&harness), &harness.caller, &body).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let answer: DetailReply = serde_json::from_str(&reply.body).unwrap();
    assert!(answer.detail.starts_with(detail), "{}", answer.detail);
}

#[rstest]
#[case::invalid_json("{", "json_invalid")]
#[case::missing_field(r#"{"pipeline":{}}"#, "missing")]
#[case::wrong_type(r#"{"pipeline":[],"test_messages":[]}"#, "value_error")]
#[tokio::test]
async fn route_answers_422_for_a_bad_body(#[case] body: &str, #[case] issue_type: &str) {
    let harness = harness(&[]);
    let reply = call(state(&harness), &harness.caller, body).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let answer: ValidationReply = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(answer.detail[0].issue_type, issue_type);
}

#[test]
fn debug_names_the_validation_failure() {
    let error = PipelineTestError::Validation(ValidationFailure(BodyError::Missing));
    assert_eq!(format!("{error:?}"), "Validation(ValidationFailure)");
}

#[tokio::test]
async fn route_answers_500_for_an_executor_error() {
    let harness = Harness::new(
        vec![guardrail("first", false), guardrail("second", false)],
        FakeOwnHooks::with_pre(
            PreScript::ReturnNonObjectMetadata(text("not an object")),
            PostScript::Nothing,
        ),
        FakeUnifiedHooks::default(),
    );
    let body = pipeline_body(
        r#"{"mode":"pre_call","steps":[{"guardrail":"first","on_pass":"next","pass_data":true},{"guardrail":"second"}]}"#,
    );
    let reply = call(state(&harness), &harness.caller, &body).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let answer: DetailReply = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(answer.detail, "metadata must be an object");
}

#[tokio::test]
async fn route_answers_500_before_the_executor_is_installed() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let empty = PipelineTestState {
        executor: Arc::new(Installed(None)),
    };
    let reply = call(empty, &harness.caller, VALID_BODY).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let answer: DetailReply = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(
        answer.detail,
        "the guardrail pipeline executor is not installed"
    );
}
