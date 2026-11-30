use std::sync::Arc;

use betterlite_guardrails::mcp_guardrail_translation::call_tool_result::CallToolResult;
use betterlite_logging::prometheus_latency::guardrail_series::GuardrailStatus;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::harness::{Harness, UnifiedAnswer};
use super::support::*;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::GuardrailEvent;
use crate::guardrails::post_call_hooks::PostCallServices;
use crate::guardrails::post_call_hooks::mcp_result::post_mcp_call_hook;

fn gated_fakes(log: &Arc<CallLog>) -> [Arc<Fake>; 5] {
    let mut first = fake("U1", Some(guardrail(Some("u1"))), log);
    first.overrides = overrides(Surface::Unified);
    let mut second = fake("U2", Some(guardrail(Some("u2"))), log);
    second.overrides = overrides(Surface::Unified);
    let mut native = fake("Native", Some(guardrail(Some("native"))), log);
    native.overrides = overrides(Surface::Unified);
    native.native_lifecycle = true;
    let own = fake("Own", Some(guardrail(Some("own"))), log);
    let mut refused_knobs = guardrail(Some("refused"));
    refused_knobs.knobs.gate = Gate::Skip;
    let mut refused = fake("Refused", Some(refused_knobs), log);
    refused.overrides = overrides(Surface::Unified);
    [
        Arc::new(first),
        Arc::new(second),
        Arc::new(native),
        Arc::new(own),
        Arc::new(refused),
    ]
}

async fn mcp_call(
    services: &PostCallServices,
    capabilities: &CallbackCapabilities,
    data: &mut JsonMap,
) -> Result<CallToolResult, ProxyHookError> {
    post_mcp_call_hook(services, tool_result("original"), data, None, capabilities).await
}

#[tokio::test]
async fn post_mcp_runs_only_unified_guardrails_gated_for_mcp_and_feeds_the_result_forward() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let fakes = gated_fakes(&log);
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    harness.unified.set_answer(UnifiedAnswer::Replace(value(
        r#"{"content":[{"text":"masked"}]}"#,
    )));
    let mut data = map("{}");
    let result = mcp_call(&services, &capabilities, &mut data).await.unwrap();
    assert_eq!(content_text(&result), Some("masked"));
    assert_eq!(
        harness.unified.seen()[1].response,
        value(r#"{"content":[{"text":"masked"}]}"#)
    );
    assert_eq!(harness.unified.seen().len(), 2);
    assert!(fakes[2].guardrail.as_ref().unwrap().events().is_empty());
    assert!(fakes[3].guardrail.as_ref().unwrap().events().is_empty());
    assert_eq!(
        fakes[4].guardrail.as_ref().unwrap().events(),
        vec![GuardrailEvent::PostMcpCall]
    );
}

#[tokio::test]
async fn post_mcp_returns_the_result_without_guardrails_or_a_guardrail_flag() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut logger = fake("Logger", None, &log);
    logger.overrides = overrides(Surface::PostCall);
    let fakes = [Arc::new(logger)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map("{}");
    let plain = post_mcp_call_hook(
        &services,
        tool_result("original"),
        &mut data,
        None,
        &capabilities,
    )
    .await
    .unwrap();
    assert_eq!(content_text(&plain), Some("original"));
    assert!(log.entries().is_empty());
    let mut guard = fake("Unified", Some(guardrail(Some("u"))), &log);
    guard.overrides = overrides(Surface::Unified);
    let guarded = [Arc::new(guard)];
    let flagged = without_hook_flags(&guarded);
    let result = post_mcp_call_hook(
        &services,
        tool_result("original"),
        &mut data,
        None,
        &flagged,
    )
    .await
    .unwrap();
    assert_eq!(content_text(&result), Some("original"));
    assert!(harness.unified.seen().is_empty());
}

#[tokio::test]
async fn post_mcp_propagates_guardrail_errors_and_records_the_mcp_hook_type() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut guard = fake("McpGuard", Some(guardrail(Some("mcp"))), &log);
    guard.overrides = overrides(Surface::Unified);
    let fakes = [Arc::new(guard)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let blocked = ProxyHookError::GuardrailRaised {
        message: "blocked".to_owned(),
        guardrail_name: Some("mcp".to_owned()),
        status: 400,
        blocked_content: true,
    };
    harness
        .unified
        .set_answer(UnifiedAnswer::Fail(blocked.clone()));
    let mut data = map("{}");
    let outcome = mcp_call(&services, &capabilities, &mut data).await;
    assert_eq!(outcome, Err(blocked));
    harness.unified.set_answer(UnifiedAnswer::Echo);
    let result = mcp_call(&services, &capabilities, &mut data).await.unwrap();
    assert_eq!(content_text(&result), Some("original"));
    let observed = harness.metrics.observed();
    assert_eq!(observed.len(), 2);
    assert_eq!(observed[0].name, "mcp");
    assert_eq!(observed[0].hook_type, "post_mcp_call");
    assert_eq!(observed[0].status, GuardrailStatus::Error);
    assert_eq!(
        observed[0].error_type.as_deref(),
        Some("GuardrailRaisedException")
    );
    assert_eq!(observed[1].status, GuardrailStatus::Success);
    assert_eq!(observed[1].hook_type, "post_mcp_call");
}

#[tokio::test]
async fn post_mcp_records_a_guardrail_without_a_name_under_its_class() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut guard = fake("NamelessGuard", Some(guardrail(None)), &log);
    guard.overrides = overrides(Surface::Unified);
    let fakes = [Arc::new(guard)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map("{}");
    post_mcp_call_hook(
        &services,
        tool_result("original"),
        &mut data,
        None,
        &capabilities,
    )
    .await
    .unwrap();
    assert_eq!(harness.metrics.observed()[0].name, "NamelessGuard");
}

#[tokio::test]
async fn post_mcp_leaves_the_result_alone_for_an_empty_or_malformed_answer() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut guard = fake("McpGuard", Some(guardrail(Some("mcp"))), &log);
    guard.overrides = overrides(Surface::Unified);
    let fakes = [Arc::new(guard)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let mut data = map("{}");
    harness.unified.set_answer(UnifiedAnswer::Nothing);
    let untouched = post_mcp_call_hook(
        &services,
        tool_result("original"),
        &mut data,
        None,
        &capabilities,
    )
    .await
    .unwrap();
    assert_eq!(content_text(&untouched), Some("original"));
    harness
        .unified
        .set_answer(UnifiedAnswer::Replace(value(r#"{"content":"bad"}"#)));
    let outcome = post_mcp_call_hook(
        &services,
        tool_result("original"),
        &mut data,
        None,
        &capabilities,
    )
    .await;
    assert!(matches!(outcome, Err(ProxyHookError::Other(_))));
}
