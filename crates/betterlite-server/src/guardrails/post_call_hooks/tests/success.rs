use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use rstest::rstest;

use super::harness::{Harness, PostScript, pipeline_guardrail};
use super::support::*;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::GuardrailEvent;
use crate::guardrails::post_call_hooks::success::post_call_success_hook;

#[tokio::test]
async fn post_call_runs_the_pipeline_before_the_sequential_guardrails() {
    let harness = Harness::new(vec![pipeline_guardrail("pipe")]);
    harness.own.set_script(PostScript::Mutate(object(vec![(
        "stage",
        text("pipeline"),
    )])));
    let log = Arc::clone(&harness.log);
    let managed = replacing("ManagedCallback", "pipe", "managed", &log);
    let sequential = replacing("SeqGuard", "seq", "seq", &log);
    let fakes = [Arc::new(managed), Arc::new(sequential)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = data_with_pipeline("post_call", "pipe");
    let original = value(r#"{"ok":true}"#);
    let response = post_call_success_hook(&services, &mut data, &auth(), original, &capabilities)
        .await
        .unwrap();
    assert_eq!(response, value(r#"{"stage":"seq"}"#));
    let pipeline_calls = harness.own.post_calls();
    assert_eq!(pipeline_calls.len(), 1);
    assert_eq!(
        pipeline_calls[0].response,
        Some(object(vec![("ok", GuardrailValue::Boolean(true))]))
    );
    assert_eq!(
        fakes[1].seen()[0].response,
        value(r#"{"stage":"pipeline"}"#)
    );
    assert!(fakes[0].seen().is_empty());
    assert!(fakes[0].guardrail.as_ref().unwrap().events().is_empty());
}

#[tokio::test]
async fn post_call_runs_parallel_guardrails_on_the_sequential_response_and_discards_their_answer() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let sequential = replacing("SeqGuard", "seq", "seq", &log);
    let par = parallel(replacing("ParGuard", "par", "par", &log));
    let mut logger = fake("Logger", None, &log);
    logger.overrides = overrides(Surface::PostCall);
    logger.answer = PostCallAnswer::Replace(value(r#"{"stage":"logger"}"#));
    let fakes = [Arc::new(sequential), Arc::new(par), Arc::new(logger)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    let response = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await
    .unwrap();
    assert_eq!(response, value(r#"{"stage":"logger"}"#));
    assert_eq!(fakes[1].seen()[0].response, value(r#"{"stage":"seq"}"#));
    assert_eq!(fakes[2].seen()[0].response, value(r#"{"stage":"seq"}"#));
    assert_eq!(
        log.entries(),
        names(&[
            "SeqGuard:post_call",
            "ParGuard:post_call",
            "Logger:post_call"
        ])
    );
}

#[tokio::test]
async fn post_call_runs_a_guardrail_a_pre_call_pipeline_manages() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let guard = replacing("PreGuard", "pre-only", "pre", &log);
    let fakes = [Arc::new(guard)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = data_with_pipeline("pre_call", "pre-only");
    let response = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await
    .unwrap();
    assert_eq!(response, value(r#"{"stage":"pre"}"#));
    assert_eq!(fakes[0].seen().len(), 1);
}

#[tokio::test]
async fn post_call_skips_a_guardrail_its_gate_refuses_and_propagates_a_gate_error() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut skipped_knobs = guardrail(Some("skipped"));
    skipped_knobs.knobs.gate = Gate::Skip;
    let skipped = fake("SkipGuard", Some(skipped_knobs), &log);
    let mut broken_knobs = guardrail(Some("broken"));
    broken_knobs.knobs.gate = Gate::Fail(GuardrailGateError::TagMode);
    let broken = fake("BrokenGuard", Some(broken_knobs), &log);
    let fakes = [Arc::new(skipped), Arc::new(broken)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    let outcome = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await;
    assert_eq!(
        outcome,
        Err(ProxyHookError::Other(
            GuardrailGateError::TagMode.to_string()
        ))
    );
    assert!(fakes[0].seen().is_empty());
    assert_eq!(
        fakes[0].guardrail.as_ref().unwrap().events(),
        vec![GuardrailEvent::PostCall]
    );
    assert!(fakes[1].seen().is_empty());
}

#[tokio::test]
async fn post_call_adopts_only_a_guardrail_answer_that_is_not_none() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let keeper = keeper("KeepGuard", "keep", &log);
    let sequential = replacing("SwapGuard", "swap", "swapped", &log);
    let fakes = [Arc::new(keeper), Arc::new(sequential)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    let original = value(r#"{"stage":"original"}"#);
    let response = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        original.clone(),
        &capabilities,
    )
    .await
    .unwrap();
    assert_eq!(response, value(r#"{"stage":"swapped"}"#));
    assert_eq!(fakes[1].seen()[0].response, original);
}

#[tokio::test]
async fn post_call_skips_a_parallel_guardrail_a_pipeline_manages() {
    let harness = Harness::new(vec![pipeline_guardrail("par-managed")]);
    let log = Arc::clone(&harness.log);
    let managed = parallel(replacing("ManagedPar", "par-managed", "managed", &log));
    let fakes = [Arc::new(managed)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = data_with_pipeline("post_call", "par-managed");
    let response = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await
    .unwrap();
    assert_eq!(response, value(r#"{"ok":true}"#));
    assert!(fakes[0].seen().is_empty());
    assert!(fakes[0].guardrail.as_ref().unwrap().events().is_empty());
}

#[tokio::test]
async fn post_call_merges_what_each_parallel_run_wrote_into_the_metadata() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut one = parallel(replacing("OneGuard", "one", "one", &log));
    one.answer = PostCallAnswer::Edit("one");
    let mut two = parallel(replacing("TwoGuard", "two", "two", &log));
    two.answer = PostCallAnswer::Edit("two");
    let fakes = [Arc::new(one), Arc::new(two)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await
    .unwrap();
    let metadata = data.get("metadata").and_then(JsonValue::as_object).unwrap();
    assert_eq!(
        metadata.get("one"),
        Some(&JsonValue::String("OneGuard".to_owned()))
    );
    assert_eq!(
        metadata.get("two"),
        Some(&JsonValue::String("TwoGuard".to_owned()))
    );
}

#[tokio::test]
async fn post_call_reports_the_first_parallel_error_that_does_not_change_the_request_flow() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut soft = parallel(replacing("SoftGuard", "soft", "soft", &log));
    soft.answer = PostCallAnswer::Fail(ProxyHookError::Other("soft".to_owned()));
    let mut flow = parallel(replacing("FlowGuard", "flow", "flow", &log));
    flow.answer = PostCallAnswer::Fail(sensitive_route_error());
    let fakes = [Arc::new(soft), Arc::new(flow)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    let outcome = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await;
    assert_eq!(outcome, Err(ProxyHookError::Other("soft".to_owned())));
    let metadata = data.get("metadata").and_then(JsonValue::as_object).unwrap();
    assert_eq!(
        metadata.get("applied_guardrails"),
        Some(&value(r#"["soft"]"#))
    );
}

#[tokio::test]
async fn post_call_reports_a_parallel_sensitive_route_error_when_it_is_the_only_one() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut flow = parallel(replacing("FlowGuard", "flow", "flow", &log));
    flow.answer = PostCallAnswer::Fail(sensitive_route_error());
    let fakes = [Arc::new(flow)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    let outcome = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await;
    assert_eq!(outcome, Err(sensitive_route_error()));
    let metadata = data.get("metadata").and_then(JsonValue::as_object).unwrap();
    assert!(!metadata.contains_key("applied_guardrails"));
}

#[tokio::test]
async fn post_call_prefers_a_later_ordinary_parallel_error_over_an_earlier_sensitive_route() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut flow = parallel(replacing("FlowGuard", "flow", "flow", &log));
    flow.answer = PostCallAnswer::Fail(sensitive_route_error());
    let raised = ProxyHookError::GuardrailRaised {
        message: "late".to_owned(),
        guardrail_name: Some("late".to_owned()),
        status: 400,
        blocked_content: false,
    };
    let mut late = parallel(replacing("LateGuard", "late", "late", &log));
    late.answer = PostCallAnswer::Fail(raised.clone());
    let fakes = [Arc::new(flow), Arc::new(late)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    let outcome = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await;
    assert_eq!(outcome, Err(raised));
}

#[tokio::test]
async fn post_call_skips_a_parallel_guardrail_its_gate_refuses_and_runs_the_others() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut knobs = guardrail(Some("skipped"));
    knobs.knobs.gate = Gate::Skip;
    let skipped = parallel(fake("SkipGuard", Some(knobs), &log));
    let running = parallel(replacing("RunGuard", "run", "ran", &log));
    let fakes = [Arc::new(skipped), Arc::new(running)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    let response = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await
    .unwrap();
    assert_eq!(response, value(r#"{"ok":true}"#));
    assert!(fakes[0].seen().is_empty());
    assert_eq!(
        fakes[0].guardrail.as_ref().unwrap().events(),
        vec![GuardrailEvent::PostCall]
    );
    assert_eq!(fakes[1].seen().len(), 1);
}

#[tokio::test]
async fn post_call_propagates_a_parallel_gate_error() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut knobs = guardrail(Some("broken"));
    knobs.knobs.gate = Gate::Fail(GuardrailGateError::TagMode);
    let broken = parallel(fake("BrokenGuard", Some(knobs), &log));
    let fakes = [Arc::new(broken)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    let outcome = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await;
    assert_eq!(
        outcome,
        Err(ProxyHookError::Other(
            GuardrailGateError::TagMode.to_string()
        ))
    );
    assert!(fakes[0].seen().is_empty());
}

#[tokio::test]
async fn post_call_runs_other_callbacks_only_when_they_override_the_hook() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut overriding = fake("Overrider", None, &log);
    overriding.overrides = overrides(Surface::PostCall);
    overriding.answer = PostCallAnswer::Replace(value(r#"{"stage":"overrider"}"#));
    let mut plain = fake("Plain", None, &log);
    plain.answer = PostCallAnswer::Replace(value(r#"{"stage":"plain"}"#));
    let fakes = [Arc::new(overriding), Arc::new(plain)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    let response = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await
    .unwrap();
    assert_eq!(response, value(r#"{"stage":"overrider"}"#));
    assert!(fakes[1].seen().is_empty());
}

#[tokio::test]
async fn post_call_propagates_other_callback_errors() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut failing = fake("FailingLogger", None, &log);
    failing.overrides = overrides(Surface::PostCall);
    failing.answer = PostCallAnswer::Fail(ProxyHookError::GuardrailRaised {
        message: "blocked".to_owned(),
        guardrail_name: None,
        status: 400,
        blocked_content: true,
    });
    let fakes = [Arc::new(failing)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{}}"#);
    let outcome = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await;
    assert_eq!(
        outcome,
        Err(ProxyHookError::GuardrailRaised {
            message: "blocked".to_owned(),
            guardrail_name: None,
            status: 400,
            blocked_content: true,
        })
    );
}

#[rstest]
#[case::embedding(
    r#"{"litellm_logging_obj":{"call_type":"embedding"}}"#,
    CallType::Embedding
)]
#[case::absent("{}", CallType::Acompletion)]
#[case::unknown(
    r#"{"litellm_logging_obj":{"call_type":"nonsense"}}"#,
    CallType::Acompletion
)]
#[case::not_a_string(r#"{"litellm_logging_obj":{"call_type":7}}"#, CallType::Acompletion)]
#[tokio::test]
async fn post_call_gives_guardrails_the_logged_call_type_or_acompletion(
    #[case] body: &str,
    #[case] expected: CallType,
) {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut unified = fake("UnifiedGuard", Some(guardrail(Some("u"))), &log);
    unified.overrides = overrides(Surface::Unified);
    let fakes = [Arc::new(unified)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(body);
    post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await
    .unwrap();
    let seen = harness.unified.seen();
    assert_eq!(seen.last().unwrap().call_type, expected);
    assert!(fakes[0].seen().is_empty());
}

#[tokio::test]
async fn post_call_defers_pipelines_for_a_pending_background_response() {
    let harness = Harness::new(vec![pipeline_guardrail("pipe")]);
    let services = harness.services();
    let mut data = map(
        r#"{"metadata":{"_guardrail_pipelines":[["policy",{"mode":"post_call","steps":[{"guardrail":"pipe"}]}]],"applied_policies":["policy"],"applied_guardrails":["pipe"]}}"#,
    );
    let pending = value(r#"{"id":"resp_1","created_at":0,"output":[],"status":"queued"}"#);
    let response = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        pending.clone(),
        &CallbackCapabilities::default(),
    )
    .await
    .unwrap();
    assert_eq!(response, pending);
    assert!(harness.own.post_calls().is_empty());
    assert_eq!(harness.deferral.asked(), names(&["policy"]));
    let metadata = data.get("metadata").and_then(JsonValue::as_object).unwrap();
    assert!(!metadata.contains_key("applied_policies"));
    assert!(!metadata.contains_key("applied_guardrails"));
}

#[tokio::test]
async fn post_call_runs_pipelines_for_a_completed_background_response() {
    let harness = Harness::new(vec![pipeline_guardrail("pipe")]);
    harness.own.set_script(PostScript::Mutate(object(vec![(
        "stage",
        text("completed"),
    )])));
    let services = harness.services();
    let mut data = data_with_pipeline("post_call", "pipe");
    let completed = value(r#"{"id":"resp_1","created_at":0,"output":[],"status":"completed"}"#);
    let response = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        completed,
        &CallbackCapabilities::default(),
    )
    .await
    .unwrap();
    assert_eq!(response, value(r#"{"stage":"completed"}"#));
    assert_eq!(harness.own.post_calls().len(), 1);
    assert!(harness.deferral.asked().is_empty());
}

#[tokio::test]
async fn post_call_gates_on_the_model_merged_data_and_keeps_the_live_data_alone() {
    let harness = Harness::new(Vec::new());
    harness
        .deployments
        .set_guardrails(Some(value(r#"["model-g"]"#)));
    let log = Arc::clone(&harness.log);
    let guard = keeper("ModelGuard", "model-g", &log);
    let fakes = [Arc::new(guard)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map(r#"{"metadata":{"model_info":{"id":"dep-1"}}}"#);
    post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await
    .unwrap();
    let gated = fakes[0].guardrail.as_ref().unwrap().gated();
    assert_eq!(gated.len(), 1);
    let gate_metadata = gated[0]
        .get("metadata")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(
        gate_metadata.get("guardrails"),
        Some(&value(r#"["model-g"]"#))
    );
    assert_eq!(harness.deployments.calls(), names(&["dep-1"]));
    let seen = fakes[0].seen();
    let live_metadata = seen[0]
        .data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert!(!live_metadata.contains_key("guardrails"));
}

#[tokio::test]
async fn post_call_gates_on_the_live_data_without_a_router() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let guard = keeper("ModelGuard", "model-g", &log);
    let fakes = [Arc::new(guard)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services_without_router();
    let data = map(r#"{"metadata":{"model_info":{"id":"dep-1"}}}"#);
    let mut request = data.clone();
    post_call_success_hook(
        &services,
        &mut request,
        &auth(),
        value(r#"{"ok":true}"#),
        &capabilities,
    )
    .await
    .unwrap();
    assert_eq!(fakes[0].guardrail.as_ref().unwrap().gated(), vec![data]);
    assert!(harness.deployments.calls().is_empty());
}

#[tokio::test]
async fn post_call_returns_the_model_merge_error() {
    let harness = Harness::new(Vec::new());
    let services = harness.services();
    let mut data = map(r#"{"metadata":"not-an-object"}"#);
    let outcome = post_call_success_hook(
        &services,
        &mut data,
        &auth(),
        value(r#"{"ok":true}"#),
        &CallbackCapabilities::default(),
    )
    .await;
    assert_eq!(
        outcome,
        Err(ProxyHookError::Other(
            "'metadata' must be an object".to_owned()
        ))
    );
}
