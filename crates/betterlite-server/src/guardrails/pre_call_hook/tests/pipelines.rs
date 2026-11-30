#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_policy::pipeline::PipelineMode;
use rstest::rstest;

use super::support::{
    Action, CallLog, FakeCallback, FakePipelines, Flag, Gate, HookParts, RecordingRecorder, auth,
    callback, guardrail, hook, map, plain_execution, request, shared,
};
use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{GuardrailEvent, ProxyCallback};
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::pipelines::has_pre_call_guardrails;
use crate::guardrails::pre_call_hook::walk::ports::PreCallMode;

struct PipelineScene {
    hook: PreCallHook,
    pipelines: Arc<FakePipelines>,
    logger: Arc<FakeCallback>,
    callbacks: Vec<Arc<dyn ProxyCallback>>,
    log: Arc<CallLog>,
    key: UserAPIKeyAuth,
}

fn pipeline_scene() -> PipelineScene {
    let log = Arc::new(CallLog::default());
    let mut fake_pipelines = FakePipelines::new(&log);
    fake_pipelines.insert = Some(("pipeline_key", JsonValue::String("done".to_owned())));
    let pipelines = Arc::new(fake_pipelines);
    let parts = HookParts {
        pipelines: Arc::<FakePipelines>::clone(&pipelines),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let mut scanning = guardrail("pii");
    scanning.scans_raw = true;
    let (_, scanner_callback) = shared(callback("Scanner", Action::Pass, &log).guarding(scanning));
    let (logger, logger_callback) = shared(callback("Logger", Action::Pass, &log));
    PipelineScene {
        hook,
        pipelines,
        logger,
        callbacks: vec![scanner_callback, logger_callback],
        log,
        key: auth(),
    }
}

#[tokio::test]
async fn pipelines_run_before_the_walk_with_the_raw_snapshot() {
    let scene = pipeline_scene();

    let returned = scene
        .hook
        .run(
            Some(&scene.key),
            Some(map(r#"{"model": "gpt-4o"}"#)),
            &scene.callbacks,
            request(PreCallMode::Full, CallType::Acompletion, None),
        )
        .await
        .expect("the walk succeeds")
        .expect("the data comes back");

    let seen = scene.pipelines.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].mode, PipelineMode::PreCall);
    assert_eq!(seen[0].raw, Some(map(r#"{"model": "gpt-4o"}"#)));
    assert!(!seen[0].had_response);
    assert_eq!(seen[0].callback_count, 2);
    assert_eq!(
        returned.get("pipeline_key"),
        Some(&JsonValue::String("done".to_owned()))
    );
}

#[tokio::test]
async fn pipeline_edits_reach_the_callback_walk() {
    let scene = pipeline_scene();

    let returned = scene
        .hook
        .run(
            Some(&scene.key),
            Some(map(r#"{"model": "gpt-4o"}"#)),
            &scene.callbacks,
            request(PreCallMode::Full, CallType::Acompletion, None),
        )
        .await
        .expect("the walk succeeds")
        .expect("the data comes back");
    assert_eq!(
        returned.get("pipeline_key"),
        Some(&JsonValue::String("done".to_owned()))
    );

    assert_eq!(
        scene.log.entries(),
        vec![
            "pipeline".to_owned(),
            "Scanner:pre_call".to_owned(),
            "Logger:pre_call".to_owned()
        ]
    );
    assert_eq!(
        scene.logger.seen()[0].get("pipeline_key"),
        Some(&JsonValue::String("done".to_owned()))
    );
}

#[tokio::test]
async fn pipelines_do_not_run_when_guardrails_are_skipped() {
    let log = Arc::new(CallLog::default());
    let pipelines = Arc::new(FakePipelines::new(&log));
    let parts = HookParts {
        pipelines: Arc::<FakePipelines>::clone(&pipelines),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let (_, logger_callback) = shared(callback("Logger", Action::Pass, &log));
    let key = auth();

    let outcome = hook
        .run(
            Some(&key),
            Some(map(r#"{"model": "gpt-4o"}"#)),
            &[logger_callback],
            request(PreCallMode::SkipGuardrails, CallType::Acompletion, None),
        )
        .await;

    assert_eq!(outcome, Ok(Some(map(r#"{"model": "gpt-4o"}"#))));
    assert!(pipelines.seen().is_empty());
    assert_eq!(log.entries(), vec!["Logger:pre_call".to_owned()]);
}

#[tokio::test]
async fn pipelines_need_the_callers_key() {
    let log = Arc::new(CallLog::default());
    let pipelines = Arc::new(FakePipelines::new(&log));
    let parts = HookParts {
        pipelines: Arc::<FakePipelines>::clone(&pipelines),
        ..HookParts::new()
    };
    let hook = hook(parts);

    let outcome = hook
        .run(
            None,
            Some(map(r#"{"model": "gpt-4o"}"#)),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, None),
        )
        .await;

    assert_eq!(outcome, Ok(Some(map(r#"{"model": "gpt-4o"}"#))));
    assert!(pipelines.seen().is_empty());
}

#[tokio::test]
async fn a_pipeline_error_stops_the_walk_and_the_metadata_still_runs() {
    let log = Arc::new(CallLog::default());
    let mut fake_pipelines = FakePipelines::new(&log);
    fake_pipelines.error = Some("pipeline down");
    let pipelines = Arc::new(fake_pipelines);
    let mut execution = plain_execution();
    execution.recorder = Arc::new(RecordingRecorder {
        log: Arc::clone(&log),
    });
    let parts = HookParts {
        pipelines: Arc::<FakePipelines>::clone(&pipelines),
        execution: Arc::new(execution),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let (logger, logger_callback) = shared(callback("Logger", Action::Pass, &log));
    let key = auth();
    let data = map(r#"{"model": "gpt-4o", "metadata": {"guardrails": ["pii"]}}"#);

    let outcome = hook
        .run(
            Some(&key),
            Some(data),
            &[logger_callback],
            request(PreCallMode::Full, CallType::Acompletion, None),
        )
        .await;

    assert_eq!(
        outcome,
        Err(ProxyHookError::Other("pipeline down".to_owned()))
    );
    assert_eq!(logger.seen().len(), 0);
    assert_eq!(
        log.entries(),
        vec!["pipeline".to_owned(), "record:pii".to_owned()]
    );
}

#[tokio::test]
async fn there_is_no_raw_snapshot_without_a_scan_raw_guardrail() {
    let log = Arc::new(CallLog::default());
    let pipelines = Arc::new(FakePipelines::new(&log));
    let parts = HookParts {
        pipelines: Arc::<FakePipelines>::clone(&pipelines),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let (_, logger_callback) = shared(callback("Logger", Action::Pass, &log));
    let key = auth();

    let returned = hook
        .run(
            Some(&key),
            Some(map(r#"{"model": "gpt-4o"}"#)),
            &[logger_callback],
            request(PreCallMode::Full, CallType::Acompletion, None),
        )
        .await
        .expect("the walk succeeds")
        .expect("the data comes back");
    assert_eq!(
        returned.get("model"),
        Some(&JsonValue::String("gpt-4o".to_owned()))
    );

    let seen = pipelines.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].raw, None);
}

#[rstest]
#[case::pipeline_listed(
    r#"{"_guardrail_pipelines": [["policy-a", {"mode": "pre_call", "steps": [{"guardrail": "pii"}]}]]}"#,
    true
)]
#[case::post_call_pipeline_listed(
    r#"{"_guardrail_pipelines": [["policy-a", {"mode": "post_call", "steps": [{"guardrail": "pii"}]}]]}"#,
    true
)]
#[case::empty_list(r#"{"_guardrail_pipelines": []}"#, false)]
#[case::value_not_a_list(r#"{"_guardrail_pipelines": "policy-a"}"#, false)]
#[case::value_null(r#"{"_guardrail_pipelines": null}"#, false)]
#[case::no_key(r#"{"request_id": "abc"}"#, false)]
fn pipelines_make_the_pre_call_guardrail_check_true(
    #[case] metadata: &str,
    #[case] expected: bool,
) {
    let cache = CallbackCache::default();
    assert_eq!(
        has_pre_call_guardrails(&cache, &map(metadata), &[]),
        Ok(expected)
    );
}

#[test]
fn a_content_enforcer_makes_the_pre_call_guardrail_check_true() {
    let log = Arc::new(CallLog::default());
    let mut enforcing = callback("Enforcer", Action::Pass, &log);
    enforcing.enforces = Flag(true);
    let (_, enforcer_callback) = shared(enforcing);
    let cache = CallbackCache::default();
    assert_eq!(
        has_pre_call_guardrails(&cache, &map("{}"), &[enforcer_callback]),
        Ok(true)
    );
}

#[test]
fn a_base_logger_never_makes_the_pre_call_guardrail_check_true() {
    let log = Arc::new(CallLog::default());
    let mut enforcing = callback("BaseLogger", Action::Pass, &log);
    enforcing.enforces = Flag(true);
    enforcing.base_logger = Flag(true);
    let (_, base_callback) = shared(enforcing);
    let cache = CallbackCache::default();
    assert_eq!(
        has_pre_call_guardrails(&cache, &map("{}"), &[base_callback]),
        Ok(false)
    );
}

#[test]
fn a_plain_callback_does_not_make_the_pre_call_guardrail_check_true() {
    let log = Arc::new(CallLog::default());
    let (_, logger_callback) = shared(callback("Logger", Action::Pass, &log));
    let cache = CallbackCache::default();
    assert_eq!(
        has_pre_call_guardrails(&cache, &map("{}"), &[logger_callback]),
        Ok(false)
    );
}

#[rstest]
#[case::gate_run(Gate::Run, true)]
#[case::gate_skip(Gate::Skip, false)]
fn a_guardrail_gate_decides_the_pre_call_guardrail_check(
    #[case] gate: Gate,
    #[case] expected: bool,
) {
    let log = Arc::new(CallLog::default());
    let mut fake = guardrail("pii");
    fake.gate = gate;
    let (holder, guard_callback) = shared(callback("PiiGuard", Action::Pass, &log).guarding(fake));
    let cache = CallbackCache::default();
    let metadata = map(r#"{"request_id": "abc"}"#);

    assert_eq!(
        has_pre_call_guardrails(&cache, &metadata, &[guard_callback]),
        Ok(expected)
    );
    let asked = holder.guardrail.as_ref().unwrap().asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, GuardrailEvent::PreCall);
    assert_eq!(asked[0].1, map(r#"{"metadata": {"request_id": "abc"}}"#));
}

#[test]
fn a_failing_gate_is_an_error() {
    let log = Arc::new(CallLog::default());
    let mut fake = guardrail("pii");
    fake.gate = Gate::Fail;
    let (_, guard_callback) = shared(callback("PiiGuard", Action::Pass, &log).guarding(fake));
    let cache = CallbackCache::default();

    assert_eq!(
        has_pre_call_guardrails(&cache, &map("{}"), &[guard_callback]),
        Err(ProxyHookError::Other(
            "the request's guardrails value is not a list".to_owned()
        ))
    );
}
