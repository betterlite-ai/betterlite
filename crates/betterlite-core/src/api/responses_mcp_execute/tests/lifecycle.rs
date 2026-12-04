#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_models::decisions::Json;
use rstest::rstest;

use crate::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_execute::logging::LogRequest;
use crate::api::responses_mcp_tool_selection::McpToolCall;

use super::fixtures::{Fault, context, headers, scripted};
use super::header_fixture::{assert_forwarded, assert_redacted, inbound_headers};

fn calls() -> Vec<McpToolCall> {
    vec![McpToolCall::Fields(BTreeMap::from([
        ("name".to_owned(), Json::Text("server-tool".to_owned())),
        ("id".to_owned(), Json::Text("call-1".to_owned())),
    ]))]
}

#[rstest]
#[case::complete(Fault::None, "rewritten", true)]
#[case::initialize_fails(Fault::Initialize, "original", false)]
#[case::pre_fails(Fault::Pre, "rewritten", true)]
#[case::post_fails(Fault::Post, "original", false)]
#[case::callback_fails(Fault::Callback, "original", true)]
#[case::success_fails(Fault::Success, "rewritten", true)]
#[tokio::test]
async fn logging_failures_are_nonfatal(
    #[case] fault: Fault,
    #[case] expected: &str,
    #[case] callback: bool,
) {
    let mut backend = scripted(
        r#"{"content":[{"type":"text","text":"original"}],"isError":true,"structuredContent":{"kept":1},"_meta":{"trace":"server"}}"#,
    );
    backend.fault = fault;
    let map = BTreeMap::from([("server-tool".to_owned(), "authorized".to_owned())]);
    let output = backend
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &calls(),
            headers: &headers(),
            context: &context(),
        })
        .await
        .unwrap();
    assert_eq!(output.tool_results[0].result, expected);
    let effects = backend.events.lock().unwrap();
    assert_eq!(effects.iter().any(|effect| effect == "callback"), callback);
    assert_eq!(
        effects.iter().any(|effect| effect == "success"),
        fault != Fault::Initialize
    );
    assert!(effects.iter().any(|effect| effect.starts_with("call:")));
    drop(effects);
    let successes = backend.successes.lock().unwrap();
    assert_eq!(successes.len(), usize::from(fault != Fault::Initialize));
    if let Some(logged) = successes.first() {
        assert!(logged.is_error);
        assert_eq!(
            logged.structured_content,
            backend.response.structured_content
        );
        assert_eq!(logged.meta, backend.response.meta);
    }
    drop(successes);
}

#[rstest]
#[case::pii(
    Fault::Pii,
    "Tool call blocked: PII entity 'email' detected by guardrail 'privacy'. PII guardrail privacy rejected entity email"
)]
#[case::guardrail(
    Fault::Guardrail,
    "Tool call blocked: Guardrail 'privacy' violation. guardrail privacy rejected the tool call"
)]
#[case::post_guardrail(Fault::Hook, "Tool call failed: MCP call failed with HTTP status 403")]
#[case::failure_logging(
    Fault::FailureHook,
    "Tool call failed: MCP call failed with HTTP status 403"
)]
#[tokio::test]
async fn failures_keep_results_and_log(#[case] fault: Fault, #[case] expected: &str) {
    let mut backend = scripted(r#"{"content":[]}"#);
    backend.fault = fault;
    backend.denied = fault == Fault::FailureHook;
    let mut auth = context();
    auth.auth = Some(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap());
    let map = BTreeMap::from([("server-tool".to_owned(), "authorized".to_owned())]);
    let mut service = backend.service();
    service.settings.traceback_lines = 7;
    let output = service
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &calls(),
            headers: &headers(),
            context: &auth,
        })
        .await
        .unwrap();
    assert_eq!(output.tool_results[0].result, expected);
    assert_eq!(
        backend.events.lock().unwrap().last().unwrap(),
        "failure:/responses/mcp/call_tool:7"
    );
}

#[rstest]
#[case::no_auth((false, true))]
#[case::no_proxy((true, false))]
#[case::neither((false, false))]
#[case::both((true, true))]
#[tokio::test]
async fn failure_hook_needs_auth_and_proxy(#[case] switches: (bool, bool)) {
    let (auth_present, proxy) = switches;
    let mut backend = scripted(r#"{"content":[]}"#);
    backend.denied = true;
    let mut context_value = context();
    if auth_present {
        context_value.auth =
            Some(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap());
    }
    context_value.proxy_logging = proxy;
    let map = BTreeMap::from([("server-tool".to_owned(), "authorized".to_owned())]);
    backend
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &calls(),
            headers: &headers(),
            context: &context_value,
        })
        .await
        .unwrap();
    assert_eq!(
        backend
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.starts_with("failure:")),
        auth_present && proxy
    );
}

#[tokio::test(start_paused = true)]
async fn times_out_tool_calls() {
    let mut backend = scripted(r#"{"content":[]}"#);
    backend.fault = Fault::Slow;
    let map = BTreeMap::from([("server-tool".to_owned(), "authorized".to_owned())]);
    let output = backend
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &calls(),
            headers: &headers(),
            context: &context(),
        })
        .await
        .unwrap();
    assert_eq!(
        output.tool_results[0].result,
        "Error executing tool: tool execution exceeded its deadline"
    );
    assert!(
        !backend
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "post")
    );
}

#[rstest]
#[case::registered_prefix("server-tool", "tool")]
#[case::unprefixed("bare", "bare")]
#[tokio::test]
async fn resolves_names_and_logs_metadata(#[case] resolved: &str, #[case] expected: &str) {
    let mut backend = scripted(r#"{"content":[]}"#);
    backend.fault = Fault::None;
    backend.resolved = resolved.to_owned();
    backend.server = Some(serde_json::from_str(r#"{"server_id":"uuid","name":"name","server_name":"server","transport":"http","mcp_info":{"server_name":"pretty","logo_url":"https://logo.test/icon","mcp_server_cost_info":{"tool":1}}}"#).unwrap());
    let map = BTreeMap::from([("server-tool".to_owned(), "authorized".to_owned())]);
    backend
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &calls(),
            headers: &headers(),
            context: &context(),
        })
        .await
        .unwrap();
    let effects = backend.events.lock().unwrap();
    assert_eq!(effects[1], "resolve:server-tool");
    assert!(!effects.iter().any(|event| event.starts_with("fallback:")));
    drop(effects);
    let metadata = backend.metadata.lock().unwrap();
    assert_eq!(metadata[0].name, expected);
    assert_eq!(metadata[0].namespaced_tool_name, "server-tool");
    assert_eq!(metadata[0].server.name.as_deref(), Some("pretty"));
    assert_eq!(
        metadata[0].server.logo_url.as_deref(),
        Some("https://logo.test/icon")
    );
    assert!(metadata[0].server.cost_info.is_some());
    drop(metadata);
}

#[tokio::test]
async fn headers_forward_unchanged_but_logs_are_redacted() {
    let backend = scripted(r#"{"content":[]}"#);
    let inbound = inbound_headers();
    let mut call_context = context();
    call_context.key_header_name = Some("x-custom".to_owned());
    call_context.upstream_header_names = vec!["X-Upstream".to_owned()];
    let map = BTreeMap::from([("server-tool".to_owned(), "authorized".to_owned())]);
    backend
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &calls(),
            headers: &inbound,
            context: &call_context,
        })
        .await
        .unwrap();
    assert_forwarded(&backend.received_headers.lock().unwrap()[0], &inbound);
    assert_redacted(&backend.requests.lock().unwrap()[0]);
}

#[rstest]
#[case::initialized(Fault::None)]
#[case::fallback(Fault::Initialize)]
#[tokio::test]
async fn hook_metadata_and_identity(#[case] fault: Fault) {
    let mut backend = scripted(r#"{"content":[]}"#);
    backend.fault = fault;
    let mut call_context = context();
    call_context.auth = Some(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap());
    call_context.call_id = Some("parent-call".to_owned());
    call_context.trace_id = Some("trace".to_owned());
    call_context.tags = vec!["tag".to_owned()];
    call_context.principal.user_id = Some("owner".to_owned());
    call_context.principal.end_user_id = Some("customer".to_owned());
    let map = BTreeMap::from([("server-tool".to_owned(), "authorized".to_owned())]);
    backend
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &calls(),
            headers: &headers(),
            context: &call_context,
        })
        .await
        .unwrap();
    assert_identity(&backend.requests.lock().unwrap()[0]);
    let hooked = backend.hook_data.lock().unwrap();
    assert_eq!(
        hooked[0].contains_key("mcp_tool_name"),
        fault == Fault::Initialize
    );
    assert_eq!(hooked[0].contains_key("model"), fault == Fault::None);
    drop(hooked);
}

fn assert_identity(log: &LogRequest) {
    assert_eq!(log.start.unwrap().timestamp(), 1);
    assert_eq!(log.data["user"], Json::Text("customer".to_owned()));
    assert_eq!(
        log.data["litellm_call_id"],
        Json::Text("parent-call".to_owned())
    );
    assert_eq!(log.data["litellm_trace_id"], Json::Text("trace".to_owned()));
    let Json::Object(metadata) = &log.data["metadata"] else {
        panic!("missing metadata")
    };
    assert_eq!(
        metadata["user_api_key_user_id"],
        Json::Text("owner".to_owned())
    );
    assert_eq!(
        metadata["tags"],
        Json::List(vec![Json::Text("tag".to_owned())])
    );
}
