use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_policy::pipeline::StepOutcome;

use super::support::{
    FakeFlag, FakeGuardrail, FakeOwnHooks, FakeTranslation, FakeUnifiedHooks, Harness, guardrail,
    object, step, text,
};
use crate::guardrails::pipeline_executor::step::run_step;

fn messages(value: &str) -> RequestData {
    RequestData::from([("messages".to_owned(), text(value))])
}

fn frames() -> Vec<StreamItem> {
    vec![StreamItem::Json(text("one")), StreamItem::Json(text("two"))]
}

#[tokio::test]
async fn stream_without_a_translation_is_an_error() {
    let harness = Harness::new(
        vec![guardrail("pii", true)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let step = step("pii");
    let mut working = messages("live");
    let mut chunks = frames();
    let setup = harness.setup("post_call", None, None::<&FakeTranslation>);
    let answer = run_step(&step, &mut working, Some(&mut chunks), &setup)
        .await
        .unwrap();
    assert_eq!(answer.outcome, StepOutcome::Error);
    assert_eq!(
        answer.error_detail.as_deref(),
        Some("Guardrail 'pii' cannot run on a stream without an endpoint translation")
    );
    assert_eq!(answer.modified_data, None);
    assert_eq!(chunks.len(), 2);
    assert!(harness.own.post_calls.lock().unwrap().is_empty());
    assert!(harness.unified.post_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stream_calls_the_translation_once_with_the_chunks_and_the_logging_object() {
    let harness = Harness::new(
        vec![guardrail("pii", true)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let translation = FakeTranslation::default();
    let step = step("pii");
    let mut working = messages("live");
    working.insert(
        "litellm_logging_obj".to_owned(),
        object(vec![("call_type", text("completion"))]),
    );
    let mut chunks = frames();
    let setup = harness.setup("post_call", None, Some(&translation));
    let answer = run_step(&step, &mut working, Some(&mut chunks), &setup)
        .await
        .unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert_eq!(answer.modified_data, None);
    assert_eq!(chunks.len(), 2);
    assert_eq!(
        working.get("applied"),
        Some(&GuardrailValue::Array(vec![text("pii")]))
    );
    assert!(harness.own.post_calls.lock().unwrap().is_empty());
    assert!(harness.unified.post_calls.lock().unwrap().is_empty());
    let scans = translation.scans.lock().unwrap();
    assert_eq!(scans.len(), 1);
    assert_eq!(scans[0].frames, 2);
    assert!(scans[0].logging);
    let scanned = scans[0].request_data.as_ref().unwrap();
    assert_eq!(scanned.get("messages"), Some(&text("live")));
    let Some(GuardrailValue::Object(metadata)) = scanned.get("metadata") else {
        panic!("the metadata override");
    };
    assert_eq!(
        metadata.get("guardrails"),
        Some(&GuardrailValue::Array(vec![text("pii")]))
    );
    drop(scans);
}

#[tokio::test]
async fn stream_with_a_raw_snapshot_scans_the_snapshot() {
    let mut fake = FakeGuardrail::new("pii", true);
    fake.flags.insert(FakeFlag::ScanRaw);
    let harness = Harness::new(
        vec![Arc::new(fake)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let translation = FakeTranslation::default();
    let step = step("pii");
    let mut working = messages("live");
    let snapshot = messages("raw");
    let mut chunks = frames();
    let setup = harness.setup("post_call", Some(&snapshot), Some(&translation));
    let answer = run_step(&step, &mut working, Some(&mut chunks), &setup)
        .await
        .unwrap();
    assert_eq!(answer.outcome, StepOutcome::Pass);
    assert_eq!(working.get("applied"), None);
    let scans = translation.scans.lock().unwrap();
    let Some(scanned) = &scans[0].request_data else {
        panic!("the translation got no request data");
    };
    assert_eq!(scanned.get("messages"), Some(&text("raw")));
    drop(scans);
}

#[tokio::test]
async fn stream_without_a_logging_object_passes_none_on() {
    let harness = Harness::new(
        vec![guardrail("pii", true)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let translation = FakeTranslation::default();
    let step = step("pii");
    let mut working = messages("live");
    let mut chunks = frames();
    let setup = harness.setup("post_call", None, Some(&translation));
    run_step(&step, &mut working, Some(&mut chunks), &setup)
        .await
        .unwrap();
    let scans = translation.scans.lock().unwrap();
    assert!(!scans[0].logging);
    drop(scans);
}
