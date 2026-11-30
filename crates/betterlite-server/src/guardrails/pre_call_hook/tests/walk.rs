#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use rstest::rstest;

use super::support::{
    Action, CallLog, EndpointCallback, FakeAlerts, FakeServiceLogging, HookParts,
    RecordingRecorder, RoutingLog, ScriptClock, at, auth, callback, guardrail, guardrail_callback,
    hook, map, metadata_field, plain_execution, request, route, shared, strings,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{GuardrailEvent, ProxyCallback};
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::walk::PreCallWalk;
use crate::guardrails::pre_call_hook::walk::ports::{EndpointPreCallHook, PreCallMode};
use crate::passthrough::EndpointType;

fn walking<'call>(
    hook: &'call PreCallHook,
    key: Option<&'call UserAPIKeyAuth>,
    mode: PreCallMode,
    call_type: CallType,
) -> PreCallWalk<'call> {
    PreCallWalk {
        hook,
        user_api_key_dict: key,
        call_type,
        mode,
        endpoint_type: EndpointType::OpenAi,
    }
}

fn routing_guardrail(
    class_name: &'static str,
    name: &'static str,
    route_to: &'static str,
    parallel: bool,
    log: &Arc<CallLog>,
) -> Arc<dyn ProxyCallback> {
    let mut fake = guardrail(name);
    fake.parallel = parallel;
    shared(guardrail_callback(
        class_name,
        fake,
        Action::Route(route(route_to)),
        log,
    ))
    .1
}

#[tokio::test]
async fn full_mode_runs_the_guardrail_then_the_other_callbacks() {
    let log = Arc::new(CallLog::default());
    let (_, guard_callback) = shared(guardrail_callback(
        "PiiGuard",
        guardrail("pii"),
        Action::Edit("guard"),
        &log,
    ));
    let (_, logger_callback) = shared(callback("Logger", Action::Edit("logger"), &log));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[guard_callback, logger_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert_eq!(
        log.entries(),
        vec!["PiiGuard:pre_call".to_owned(), "Logger:pre_call".to_owned()]
    );
    assert_eq!(
        data.get("guard"),
        Some(&JsonValue::String("PiiGuard".to_owned()))
    );
    assert_eq!(
        data.get("logger"),
        Some(&JsonValue::String("Logger".to_owned()))
    );
    assert_eq!(
        metadata_field(&data, "metadata", "_pre_call_executed_guardrails"),
        Some(&JsonValue::Array(strings(&["pii"])))
    );
}

#[rstest]
#[case::full(PreCallMode::Full, true, true)]
#[case::guardrails_only(PreCallMode::GuardrailsOnly, true, false)]
#[case::skip_guardrails(PreCallMode::SkipGuardrails, false, true)]
#[tokio::test]
async fn modes_decide_which_callbacks_run(
    #[case] mode: PreCallMode,
    #[case] guard_runs: bool,
    #[case] logger_runs: bool,
) {
    let log = Arc::new(CallLog::default());
    let (guard, guard_callback) = shared(guardrail_callback(
        "PiiGuard",
        guardrail("pii"),
        Action::Edit("guard"),
        &log,
    ));
    let (logger, logger_callback) = shared(callback("Logger", Action::Edit("logger"), &log));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(&hook, Some(&key), mode, CallType::Acompletion)
        .walk(&[guard_callback, logger_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert_eq!(data.contains_key("guard"), guard_runs);
    assert_eq!(data.contains_key("logger"), logger_runs);
    assert_eq!(
        guard.guardrail.as_ref().unwrap().marks().len(),
        usize::from(guard_runs)
    );
    assert_eq!(logger.seen().len(), usize::from(logger_runs));
}

#[tokio::test]
async fn a_content_enforcing_callback_runs_in_guardrails_only_mode() {
    let log = Arc::new(CallLog::default());
    let mut enforcing = callback("Enforcer", Action::Edit("enforced"), &log);
    enforcing.enforces = true;
    let (enforcer, enforcer_callback) = shared(enforcing);
    let (logger, logger_callback) = shared(callback("Logger", Action::Edit("logger"), &log));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(
        &hook,
        Some(&key),
        PreCallMode::GuardrailsOnly,
        CallType::Acompletion,
    )
    .walk(&[enforcer_callback, logger_callback], &mut data, None)
    .await;

    assert_eq!(outcome, Ok(()));
    assert_eq!(
        data.get("enforced"),
        Some(&JsonValue::String("Enforcer".to_owned()))
    );
    assert!(!data.contains_key("logger"));
    assert_eq!(enforcer.seen().len(), 1);
}

#[tokio::test]
async fn a_callback_without_its_own_pre_call_hook_is_skipped_in_the_loop() {
    let log = Arc::new(CallLog::default());
    let mut plain = callback("Plain", Action::Edit("plain"), &log);
    plain.pre_call = false;
    let (plain, plain_callback) = shared(plain);
    let (logger, logger_callback) = shared(callback("Logger", Action::Pass, &log));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[plain_callback, logger_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert!(!data.contains_key("plain"));
    assert_eq!(plain.seen().len(), 0);
    assert_eq!(logger.seen().len(), 1);
}

#[tokio::test]
async fn the_short_cut_still_records_the_listed_guardrails() {
    let log = Arc::new(CallLog::default());
    let mut execution = plain_execution();
    execution.recorder = Arc::new(RecordingRecorder {
        log: Arc::clone(&log),
    });
    let parts = HookParts {
        execution: Arc::new(execution),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o", "metadata": {"guardrails": ["pii"]}}"#);

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert_eq!(log.entries(), vec!["record:pii".to_owned()]);
    assert_eq!(
        metadata_field(&data, "metadata", "applied_guardrails"),
        Some(&JsonValue::Array(strings(&["pii"])))
    );
}

#[tokio::test]
async fn a_pipeline_managed_guardrail_is_skipped() {
    let log = Arc::new(CallLog::default());
    let (managed, managed_callback) = shared(guardrail_callback(
        "PiiGuard",
        guardrail("pii"),
        Action::Edit("pii_edit"),
        &log,
    ));
    let (other, other_callback) = shared(guardrail_callback(
        "Other",
        guardrail("other"),
        Action::Edit("other_edit"),
        &log,
    ));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(
        r#"{"model": "gpt-4o", "metadata": {"_guardrail_pipelines": [["policy-a", {"mode": "pre_call", "steps": [{"guardrail": "pii"}]}]]}}"#,
    );

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[managed_callback, other_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert!(!data.contains_key("pii_edit"));
    assert_eq!(managed.guardrail.as_ref().unwrap().asked().len(), 0);
    assert_eq!(
        data.get("other_edit"),
        Some(&JsonValue::String("Other".to_owned()))
    );
    assert_eq!(
        other.guardrail.as_ref().unwrap().marks(),
        vec!["other".to_owned()]
    );
}

#[tokio::test]
async fn a_pipeline_managed_parallel_guardrail_never_runs() {
    let log = Arc::new(CallLog::default());
    let mut parallel = guardrail("pii");
    parallel.parallel = true;
    let (managed, managed_callback) = shared(guardrail_callback(
        "PiiGuard",
        parallel,
        Action::Edit("pii_edit"),
        &log,
    ));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(
        r#"{"model": "gpt-4o", "metadata": {"_guardrail_pipelines": [["policy-a", {"mode": "pre_call", "steps": [{"guardrail": "pii"}]}]]}}"#,
    );

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[managed_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert_eq!(managed.guardrail.as_ref().unwrap().asked().len(), 0);
    assert!(!data.contains_key("pii_edit"));
}

#[tokio::test]
async fn an_unnamed_guardrail_is_never_pipeline_managed() {
    let log = Arc::new(CallLog::default());
    let (unnamed, unnamed_callback) = shared(guardrail_callback(
        "Unnamed",
        guardrail(""),
        Action::Pass,
        &log,
    ));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(
        r#"{"model": "gpt-4o", "metadata": {"_guardrail_pipelines": [["policy-a", {"mode": "pre_call", "steps": [{"guardrail": ""}]}]]}}"#,
    );

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[unnamed_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert_eq!(unnamed.guardrail.as_ref().unwrap().asked().len(), 1);
    assert_eq!(
        unnamed.guardrail.as_ref().unwrap().marks(),
        vec![String::new()]
    );
}

#[tokio::test]
async fn parallel_guardrails_run_after_the_walk_and_their_edits_are_discarded() {
    let log = Arc::new(CallLog::default());
    let (logger, logger_callback) = shared(callback("Logger", Action::Edit("logger"), &log));
    let mut parallel = guardrail("slow");
    parallel.parallel = true;
    let (slow, slow_callback) = shared(guardrail_callback(
        "Slow",
        parallel,
        Action::Edit("slow_edit"),
        &log,
    ));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[logger_callback, slow_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert_eq!(
        log.entries(),
        vec!["Logger:pre_call".to_owned(), "Slow:pre_call".to_owned()]
    );
    assert!(!data.contains_key("slow_edit"));
    assert_eq!(
        metadata_field(&data, "metadata", "_pre_call_executed_guardrails"),
        Some(&JsonValue::Array(strings(&["slow"])))
    );
}

#[tokio::test]
async fn a_scan_raw_guardrail_reads_the_snapshot_before_earlier_edits() {
    let log = Arc::new(CallLog::default());
    let (_, editor_callback) = shared(callback("Editor", Action::Edit("edited"), &log));
    let mut scanning = guardrail("scanner");
    scanning.scans_raw = true;
    let (scanner, scanner_callback) = shared(guardrail_callback(
        "Scanner",
        scanning,
        Action::Edit("scan_edit"),
        &log,
    ));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[editor_callback, scanner_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert_eq!(
        data.get("edited"),
        Some(&JsonValue::String("Editor".to_owned()))
    );
    assert!(!data.contains_key("scan_edit"));
    let asked = scanner.guardrail.as_ref().unwrap().asked();
    assert_eq!(asked.len(), 1);
    assert!(!asked[0].1.contains_key("edited"));
    assert_eq!(
        metadata_field(&data, "metadata", "_pre_call_executed_guardrails"),
        Some(&JsonValue::Array(strings(&["scanner"])))
    );
}

#[tokio::test]
async fn the_first_guardrail_route_wins_and_the_walk_continues() {
    let log = Arc::new(CallLog::default());
    let routing = Arc::new(RoutingLog::default());
    let mut execution = plain_execution();
    execution.sensitive_routing = Some(routing.clone());
    let parts = HookParts {
        execution: Arc::new(execution),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let first_callback = routing_guardrail("First", "first", "model-a", false, &log);
    let second_callback = routing_guardrail("Second", "second", "model-b", false, &log);
    let (watcher, watcher_callback) = shared(callback("Watcher", Action::Pass, &log));
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);
    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(
            &[first_callback, second_callback, watcher_callback],
            &mut data,
            None,
        )
        .await;
    assert_eq!(outcome, Ok(()));
    assert_eq!(routing.entries(), vec!["session-1:model-a:pii".to_owned()]);
    assert_eq!(
        data.get("model"),
        Some(&JsonValue::String("model-a".to_owned()))
    );
    assert_eq!(
        watcher.seen()[0].get("model"),
        Some(&JsonValue::String("gpt-4o".to_owned()))
    );
    assert_eq!(
        metadata_field(&data, "metadata", "sensitive_data_routing_applied"),
        Some(&JsonValue::Bool(true))
    );
}

#[tokio::test]
async fn a_route_escaping_the_parallel_guardrails_reroutes_the_request() {
    let log = Arc::new(CallLog::default());
    let routing = Arc::new(RoutingLog::default());
    let mut execution = plain_execution();
    execution.sensitive_routing = Some(routing.clone());
    let parts = HookParts {
        execution: Arc::new(execution),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let route_callback = routing_guardrail("Router", "pii", "model-a", true, &log);
    let key = auth();

    let returned = hook
        .run(
            Some(&key),
            Some(map(r#"{"model": "gpt-4o"}"#)),
            &[route_callback],
            request(PreCallMode::Full, CallType::Acompletion, None),
        )
        .await
        .expect("the escaping route is handled")
        .expect("the request survives");

    assert_eq!(routing.entries(), vec!["session-1:model-a:pii".to_owned()]);
    assert_eq!(
        returned.get("model"),
        Some(&JsonValue::String("model-a".to_owned()))
    );
    assert_eq!(
        metadata_field(&returned, "metadata", "sensitive_data_routing_applied"),
        Some(&JsonValue::Bool(true))
    );
}

#[tokio::test]
async fn a_failing_callback_still_records_the_metadata_guardrails() {
    let log = Arc::new(CallLog::default());
    let mut execution = plain_execution();
    execution.recorder = Arc::new(RecordingRecorder {
        log: Arc::clone(&log),
    });
    let parts = HookParts {
        execution: Arc::new(execution),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let (_, failing_callback) = shared(callback(
        "Failing",
        Action::Fail(ProxyHookError::Other("boom".to_owned())),
        &log,
    ));
    let key = auth();
    let data = map(r#"{"model": "gpt-4o", "metadata": {"guardrails": ["pii"]}}"#);

    let outcome = hook
        .run(
            Some(&key),
            Some(data),
            &[failing_callback],
            request(PreCallMode::Full, CallType::Acompletion, None),
        )
        .await;

    assert_eq!(outcome, Err(ProxyHookError::Other("boom".to_owned())));
    assert_eq!(
        log.entries(),
        vec!["Failing:pre_call".to_owned(), "record:pii".to_owned()]
    );
}

#[rstest]
#[case::full(PreCallMode::Full, true)]
#[case::guardrails_only(PreCallMode::GuardrailsOnly, false)]
#[case::skip_guardrails(PreCallMode::SkipGuardrails, true)]
#[tokio::test]
async fn the_hanging_check_starts_outside_guardrails_only_mode(
    #[case] mode: PreCallMode,
    #[case] checked: bool,
) {
    let alerts = Arc::new(FakeAlerts::default());
    let parts = HookParts {
        alerts: alerts.clone(),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let key = auth();
    let request_data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = hook
        .run(
            Some(&key),
            Some(request_data.clone()),
            &[],
            request(mode, CallType::Acompletion, None),
        )
        .await;

    let expected = if checked {
        vec![Some(request_data)]
    } else {
        Vec::new()
    };
    assert_eq!(outcome, Ok(Some(map(r#"{"model": "gpt-4o"}"#))));
    assert_eq!(alerts.calls(), expected);
}

#[tokio::test]
async fn a_missing_request_data_returns_none_after_the_hanging_check() {
    let alerts = Arc::new(FakeAlerts::default());
    let parts = HookParts {
        alerts: alerts.clone(),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let key = auth();

    let outcome = hook
        .run(
            Some(&key),
            None,
            &[],
            request(PreCallMode::Full, CallType::Acompletion, None),
        )
        .await;

    assert_eq!(outcome, Ok(None));
    assert_eq!(alerts.calls(), vec![None]);
}

#[tokio::test]
async fn callbacks_slower_than_the_threshold_are_reported() {
    let log = Arc::new(CallLog::default());
    let service = Arc::new(FakeServiceLogging::default());
    let mut execution = plain_execution();
    execution.clock = Arc::new(ScriptClock::new(vec![at(0), at(11), at(0), at(10)]));
    let parts = HookParts {
        execution: Arc::new(execution),
        service_logging: Some(service.clone()),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let (_, slow_callback) = shared(callback("Slow", Action::Pass, &log));
    let (_, fast_callback) = shared(callback("Fast", Action::Pass, &log));
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[slow_callback, fast_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    let calls = service.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].class_name, "Slow".to_owned());
    assert_eq!(calls[0].duration, Duration::from_millis(11));
    assert_eq!(calls[0].start, at(0));
    assert_eq!(calls[0].end, at(11));
    assert!(calls[0].keyed);
}

#[tokio::test]
async fn a_routed_callback_is_reported_but_a_failing_one_is_not() {
    let log = Arc::new(CallLog::default());
    let service = Arc::new(FakeServiceLogging::default());
    let mut execution = plain_execution();
    execution.clock = Arc::new(ScriptClock::new(vec![at(100), at(120), at(200)]));
    let parts = HookParts {
        execution: Arc::new(execution),
        service_logging: Some(service.clone()),
        ..HookParts::new()
    };
    let hook = hook(parts);
    let (_, router_callback) = shared(callback("Router", Action::Route(route("model-a")), &log));
    let (_, failing_callback) = shared(callback(
        "Failing",
        Action::Fail(ProxyHookError::Other("boom".to_owned())),
        &log,
    ));
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[router_callback, failing_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Err(ProxyHookError::Other("boom".to_owned())));
    let calls = service.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].class_name, "Router".to_owned());
    assert_eq!(calls[0].duration, Duration::from_millis(20));
}

#[tokio::test]
async fn a_callback_that_answers_with_data_replaces_the_request() {
    let log = Arc::new(CallLog::default());
    let replacement = map(r#"{"model": "replacement", "messages": []}"#);
    let (_, replacing_callback) = shared(callback(
        "Replacer",
        Action::Replace(replacement.clone()),
        &log,
    ));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[replacing_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert_eq!(data, replacement);
}

#[tokio::test]
async fn a_text_answer_from_a_proxy_hook_becomes_a_400() {
    let log = Arc::new(CallLog::default());
    let (_, refusing_callback) = shared(callback("Refuser", Action::Text("no".to_owned()), &log));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion)
        .walk(&[refusing_callback], &mut data, None)
        .await;

    assert_eq!(
        outcome,
        Err(ProxyHookError::Http {
            status: 400,
            detail: r#"{"error":"no"}"#.to_owned(),
        })
    );
}

#[rstest]
#[case::mcp_with_key(CallType::CallMcpTool, true, true, None)]
#[case::mcp_without_key(CallType::CallMcpTool, false, false, None)]
#[case::chat_without_key(
    CallType::Acompletion,
    false,
    false,
    Some("the pre-call hook of Logger needs the caller's key")
)]
#[tokio::test]
async fn a_mcp_call_without_a_key_skips_the_proxy_hooks(
    #[case] call_type: CallType,
    #[case] keyed: bool,
    #[case] runs: bool,
    #[case] expected_error: Option<&'static str>,
) {
    let log = Arc::new(CallLog::default());
    let (logger, logger_callback) = shared(callback("Logger", Action::Edit("logger"), &log));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);
    let walk = if keyed {
        walking(&hook, Some(&key), PreCallMode::Full, call_type)
    } else {
        walking(&hook, None, PreCallMode::Full, call_type)
    };

    let outcome = walk.walk(&[logger_callback], &mut data, None).await;

    match expected_error {
        Some(message) => assert_eq!(outcome, Err(ProxyHookError::Other(message.to_owned()))),
        None => assert_eq!(outcome, Ok(())),
    }
    assert_eq!(logger.seen().len(), usize::from(runs));
}

#[tokio::test]
async fn an_mcp_call_asks_the_guardrail_gate_for_the_pre_mcp_event() {
    let log = Arc::new(CallLog::default());
    let (guard, guard_callback) = shared(guardrail_callback(
        "PiiGuard",
        guardrail("pii"),
        Action::Pass,
        &log,
    ));
    let hook = hook(HookParts::new());
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);

    let outcome = walking(&hook, Some(&key), PreCallMode::Full, CallType::CallMcpTool)
        .walk(&[guard_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    let asked = guard.guardrail.as_ref().unwrap().asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, GuardrailEvent::PreMcpCall);
}

#[tokio::test]
async fn only_the_registered_limiter_receives_the_endpoint_type() {
    let log = Arc::new(CallLog::default());
    let limiter = Arc::new(EndpointCallback {
        class_name: "Limiter",
        log: Arc::clone(&log),
    });
    let other = Arc::new(EndpointCallback {
        class_name: "Other",
        log: Arc::clone(&log),
    });
    let registered: Arc<dyn EndpointPreCallHook> = Arc::clone(&limiter);
    let limiter_callback: Arc<dyn ProxyCallback> = Arc::clone(&limiter);
    let other_callback: Arc<dyn ProxyCallback> = Arc::clone(&other);
    let hook = hook(HookParts::new());
    hook.set_endpoint_pre_call_hook(registered);
    let key = auth();
    let mut data = map(r#"{"model": "gpt-4o"}"#);
    let mut walk = walking(&hook, Some(&key), PreCallMode::Full, CallType::Acompletion);
    walk.endpoint_type = EndpointType::VertexAi;

    let outcome = walk
        .walk(&[limiter_callback, other_callback], &mut data, None)
        .await;

    assert_eq!(outcome, Ok(()));
    assert_eq!(
        log.entries(),
        vec![
            "Limiter:endpoint:VertexAi".to_owned(),
            "Other:pre_call".to_owned()
        ]
    );
    assert_eq!(
        data.get("endpoint"),
        Some(&JsonValue::String("VertexAi".to_owned()))
    );
}
