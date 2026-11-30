#![cfg(test)]

use std::sync::Arc;

use rstest::rstest;

use super::support::{CallLog, RecordingRecorder, map, metadata_field, plain_execution, value};
use crate::guardrails::hook_execution::execute::HookExecution;
use crate::guardrails::pre_call_hook::metadata::process_guardrail_metadata;

fn recording(log: &Arc<CallLog>) -> HookExecution {
    let mut execution = plain_execution();
    execution.recorder = Arc::new(RecordingRecorder {
        log: Arc::clone(log),
    });
    execution
}

#[rstest]
#[case::records_the_listed_names(
    r#"{"metadata": {"guardrails": ["pii", "block"]}}"#,
    "metadata",
    Some(r#"["pii", "block"]"#)
)]
#[case::keeps_an_already_applied_name(
    r#"{"metadata": {"guardrails": ["pii"], "applied_guardrails": ["pii"]}}"#,
    "metadata",
    Some(r#"["pii"]"#)
)]
#[case::adds_only_the_pending_names(
    r#"{"metadata": {"guardrails": ["pii", "block"], "applied_guardrails": ["pii"]}}"#,
    "metadata",
    Some(r#"["pii", "block"]"#)
)]
#[case::falls_back_to_litellm_metadata(
    r#"{"litellm_metadata": {"guardrails": ["pii"]}}"#,
    "litellm_metadata",
    Some(r#"["pii"]"#)
)]
#[case::metadata_guardrails_win(
    r#"{"metadata": {"guardrails": ["pii"]}, "litellm_metadata": {"guardrails": ["block"]}}"#,
    "litellm_metadata",
    Some(r#"["pii"]"#)
)]
#[case::ignores_a_non_list(r#"{"metadata": {"guardrails": "pii"}}"#, "metadata", None)]
#[case::ignores_an_empty_list(r#"{"metadata": {"guardrails": []}}"#, "metadata", None)]
#[case::skips_non_string_entries(
    r#"{"metadata": {"guardrails": ["pii", 7]}}"#,
    "metadata",
    Some(r#"["pii"]"#)
)]
#[case::treats_a_non_list_applied_field_as_empty(
    r#"{"metadata": {"guardrails": ["pii"], "applied_guardrails": "pii"}}"#,
    "metadata",
    Some(r#"["pii"]"#)
)]
#[case::treats_a_null_applied_field_as_empty(
    r#"{"metadata": {"guardrails": ["pii"], "applied_guardrails": null}}"#,
    "metadata",
    Some(r#"["pii"]"#)
)]
#[case::no_metadata_key("{}", "metadata", None)]
fn listed_guardrails_reach_the_applied_list(
    #[case] data: &str,
    #[case] bucket: &str,
    #[case] expected: Option<&str>,
) {
    let log = Arc::new(CallLog::default());
    let execution = recording(&log);
    let mut request = map(data);

    process_guardrail_metadata(&execution, &mut request);

    let wanted = expected.map(value);
    assert_eq!(
        metadata_field(&request, bucket, "applied_guardrails"),
        wanted.as_ref()
    );
}

#[test]
fn the_recorded_names_go_through_the_recorder() {
    let log = Arc::new(CallLog::default());
    let execution = recording(&log);
    let mut data = map(r#"{"metadata": {"guardrails": ["pii", "block"]}}"#);

    process_guardrail_metadata(&execution, &mut data);

    assert_eq!(
        log.entries(),
        vec!["record:pii".to_owned(), "record:block".to_owned()]
    );
}

#[test]
fn already_applied_guardrails_are_not_recorded_again() {
    let log = Arc::new(CallLog::default());
    let execution = recording(&log);
    let mut data = map(r#"{"metadata": {"guardrails": ["pii"], "applied_guardrails": ["pii"]}}"#);

    process_guardrail_metadata(&execution, &mut data);

    assert!(log.entries().is_empty());
    assert_eq!(
        metadata_field(&data, "metadata", "applied_guardrails"),
        Some(&value(r#"["pii"]"#))
    );
}

#[test]
fn pending_names_extend_an_existing_applied_list() {
    let log = Arc::new(CallLog::default());
    let execution = recording(&log);
    let mut data =
        map(r#"{"metadata": {"guardrails": ["pii", "block"], "applied_guardrails": []}}"#);

    process_guardrail_metadata(&execution, &mut data);

    assert_eq!(
        metadata_field(&data, "metadata", "applied_guardrails"),
        Some(&value(r#"["pii", "block"]"#))
    );
}
