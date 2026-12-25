use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::request_headers::raw_headers::DUPLICATE_AUTHORIZATION_DETAIL;
use betterlite_mcp::server_utils::env_vars::MCPMissingUserEnvVarsError;
use betterlite_mcp::wire_compat::result_conversion::INPUT_REQUIRED_UNSUPPORTED;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use secrecy::ExposeSecret as _;

use crate::api::mcp_rest_tools::reply::ToolListReply;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;

use super::super::ToolCallState;
use super::super::failure::{GuardrailBlock, PiiBlock, ToolCallFailure};
use super::super::ports::ToolCallMetadata;
use super::support::{
    ALPHA, CallSpec, FakeDeps, FakeLogs, FakePreCall, HookReply, OAUTH_V1, PASSTHROUGH, RESTRICTED,
    ToolReply, auth, credential, decode, detail_text, detail_value, input_required,
    proxy_exception, respond, rest_error, server, start_time, state, state_with, text_of,
    text_result, upstream_auth_error, user_auth,
};

fn body(name: &str, server_id: &str, arguments: &str) -> String {
    format!(r#"{{"name":"{name}","server_id":"{server_id}","arguments":{arguments}}}"#)
}

fn allow(ids: &[&str]) -> FakeDeps {
    FakeDeps {
        allowed: ids.iter().map(|id| (*id).to_owned()).collect(),
        // ast-grep-ignore: no-default-struct-update - the fixture sets only the allowed server ids
        ..FakeDeps::default()
    }
}

fn call(server_id: &str) -> CallSpec {
    CallSpec::json(&body("echo", server_id, "{}"))
}

async fn run_direct_success() -> (
    ToolListReply,
    ToolCallState<FakeDeps, FakeLogs>,
    Arc<FakePreCall>,
) {
    let pre_call = FakePreCall::passing();
    let state = state_with(
        allow(&["s1"]),
        FakeLogs::default(),
        vec![server(ALPHA)],
        Arc::clone(&pre_call),
    );
    let reply = respond(
        &state,
        &user_auth(),
        CallSpec::json(
            r#"{"name":"echo","server_id":"s1","arguments":{"q":"hi"},"metadata":{"trace":"t1"}}"#,
        )
        .header("x-mcp-auth", "client-token")
        .header("authorization", "Bearer caller")
        .header("x-mcp-al-key", "server-key")
        .peer("198.51.100.7")
        .base_url("http://proxy:4000"),
    )
    .await;
    (reply, state, pre_call)
}

#[tokio::test]
async fn direct_call_runs_pre_call_stamps_executes_and_logs_success() {
    let (reply, state, pre_call) = run_direct_success().await;
    assert_eq!(reply.status, 200);
    let result: CallToolResult = decode(&reply);
    assert_eq!(result, text_result("ok"));

    let calls = pre_call.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].skip_guardrails);
    assert_eq!(calls[0].route_type, RouteType::CallMcpTool);
    assert_eq!(calls[0].model, None);
    assert_eq!(calls[0].version, None);
    assert_eq!(
        calls[0].data.get("model"),
        Some(&JsonValue::String("MCP: echo".to_owned()))
    );
    let metadata = calls[0]
        .data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("metadata");
    assert_eq!(
        metadata.get("model_group"),
        Some(&JsonValue::String("MCP: echo".to_owned()))
    );
    assert_eq!(
        metadata.get("trace"),
        Some(&JsonValue::String("t1".to_owned()))
    );
    assert_eq!(
        state.logs.stamps(),
        vec![ToolCallMetadata {
            name: "echo".to_owned(),
            mcp_server_name: "alpha".to_owned(),
        }]
    );
}

#[tokio::test]
async fn direct_call_executes_with_the_parsed_headers_and_client_context() {
    let (_reply, state, _pre_call) = run_direct_success().await;
    let executed_calls = state.ports.executed.lock().expect("executed");
    assert_eq!(executed_calls.len(), 1);
    let executed = &executed_calls[0];
    assert_eq!(executed.name, "echo");
    assert_eq!(
        executed.arguments.get("q"),
        Some(&Json::Text("hi".to_owned()))
    );
    assert_eq!(executed.allowed_ids, vec!["s1".to_owned()]);
    assert_eq!(executed.requested_server_id, "s1");
    assert_eq!(executed.auth_user.as_deref(), Some("u1"));
    assert_eq!(
        executed.headers.mcp_auth_header.as_deref(),
        Some("client-token")
    );
    assert_eq!(
        executed
            .server_auth_headers
            .get("al")
            .and_then(|values| values.get("key"))
            .map(|value| value.expose_secret().to_owned()),
        Some("server-key".to_owned())
    );
    assert_eq!(executed.headers.oauth2_headers, None);
    assert_eq!(executed.client_ip.as_deref(), Some("198.51.100.7"));
    assert_eq!(
        executed
            .headers
            .raw_headers
            .get("authorization")
            .map(String::as_str),
        Some("Bearer caller")
    );
    assert!(executed.start_time >= start_time());
    // significant_drop_tightening cannot see that the assertions read through the guard
    drop(executed_calls);
}

#[tokio::test]
async fn direct_call_logs_the_stamped_data_and_its_windows() {
    let (_reply, state, _pre_call) = run_direct_success().await;
    let call_data = state.logs.call_data.lock().expect("log data");
    let log_data = call_data.first().expect("a call log");
    assert_eq!(
        log_data.get("model"),
        Some(&Json::Text("MCP: echo".to_owned()))
    );
    assert_eq!(
        log_data.get("mcp_auth_header"),
        Some(&Json::Text("client-token".to_owned()))
    );
    let Some(Json::Object(raw)) = log_data.get("raw_headers") else {
        panic!("the raw headers are logged as an object");
    };
    assert_eq!(
        raw.get("authorization"),
        Some(&Json::Text("Bearer caller".to_owned()))
    );
    assert!(log_data.contains_key("mcp_server_auth_headers"));
    drop(call_data);

    assert_eq!(state.logs.events(), vec!["call:hook", "call:success"]);
    let windows = state.logs.windows.lock().expect("windows");
    assert_eq!(windows.len(), 2);
    let start = state.ports.executed.lock().expect("executed")[0].start_time;
    assert_eq!(windows[0].1.start, start);
    assert!(windows[0].1.end >= windows[0].1.start);
    drop(windows);
    assert!(
        state
            .logs
            .failure_hook_data
            .lock()
            .expect("hook data")
            .is_empty()
    );
}

#[tokio::test]
async fn direct_call_does_not_forward_an_empty_auth_header() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1").header("x-mcp-auth", "")).await;
    assert_eq!(reply.status, 200);
    let executed = state.ports.executed.lock().expect("executed");
    assert_eq!(executed[0].headers.mcp_auth_header, None);
    drop(executed);
    let log_data = state.logs.call_data.lock().expect("log data");
    assert!(!log_data[0].contains_key("mcp_auth_header"));
    // significant_drop_tightening cannot see that the assertion reads through the guard
    drop(log_data);
}

#[tokio::test]
async fn direct_call_converts_an_input_required_result_to_the_legacy_text() {
    let ports = FakeDeps {
        execute: ToolReply::InputRequired(input_required()),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 200);
    let result: CallToolResult = decode(&reply);
    assert!(result.is_error);
    assert_eq!(
        result.content,
        text_result(INPUT_REQUIRED_UNSUPPORTED).content
    );
    assert_eq!(
        state.logs.events(),
        vec![
            "call:hook",
            "call:suppress",
            "call:failure:MCPToolResultError",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
}

#[tokio::test]
async fn direct_call_pre_call_http_failure_logs_and_replies() {
    let logs = FakeLogs::default();
    let pre_call = FakePreCall::failing(PreCallFailure::Http {
        status: 400,
        detail: JsonValue::String("invalid".to_owned()),
    });
    let state = state_with(
        allow(&["s1"]),
        logs,
        vec![server(ALPHA)],
        Arc::clone(&pre_call),
    );
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 400);
    assert_eq!(detail_text(&reply), "invalid");
    assert!(state.ports.executed.lock().expect("executed").is_empty());
    assert!(state.logs.call_data.lock().expect("call data").is_empty());
    let failure_data = state.logs.failure_log_data.lock().expect("failure data");
    assert_eq!(failure_data.len(), 1);
    assert_eq!(
        failure_data[0].get("model"),
        Some(&Json::Text("MCP: echo".to_owned()))
    );
    drop(failure_data);
    assert_eq!(
        state.logs.events(),
        vec![
            "failure:failure:HTTPException",
            "failure:post_call_failure:/mcp/call_tool",
        ]
    );
}

#[tokio::test]
async fn direct_call_pre_call_rate_limit_keeps_the_headers() {
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: JsonValue::String("slow down".to_owned()),
        headers: Some(BTreeMap::from([(
            "retry-after".to_owned(),
            JsonValue::String("3".to_owned()),
        )])),
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .expect("rate limit");
    let pre_call = FakePreCall::failing(PreCallFailure::RateLimited(Box::new(limited)));
    let state = state_with(
        allow(&["s1"]),
        FakeLogs::default(),
        vec![server(ALPHA)],
        pre_call,
    );
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 429);
    assert_eq!(
        reply.headers.get("retry-after").map(String::as_str),
        Some("3")
    );
    assert_eq!(detail_text(&reply), "slow down");
}

#[tokio::test]
async fn direct_call_pre_call_proxy_exception_is_a_500() {
    let exception = proxy_exception("routing broke", "RoutingError");
    let pre_call = FakePreCall::failing(PreCallFailure::Proxy(Box::new(exception)));
    let state = state_with(
        allow(&["s1"]),
        FakeLogs::default(),
        vec![server(ALPHA)],
        pre_call,
    );
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 500);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "internal_server_error");
    assert_eq!(
        text_of(&detail, "message"),
        "An unexpected error occurred: routing broke"
    );
}

#[tokio::test]
async fn direct_call_reads_the_pre_call_result_data() {
    let replaced: JsonMap = serde_json::from_str(
        r#"{"model":"MCP: echo","metadata":{"model_group":"MCP: echo"},"trace_id":"abc"}"#,
    )
    .expect("replacement");
    let pre_call = FakePreCall::replacing(replaced);
    let state = state_with(
        allow(&["s1"]),
        FakeLogs::default(),
        vec![server(ALPHA)],
        pre_call,
    );
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 200);
    let executed = state.ports.executed.lock().expect("executed");
    assert_eq!(
        executed[0].request_data.get("trace_id"),
        Some(&Json::Text("abc".to_owned()))
    );
}

#[tokio::test]
async fn direct_call_denies_a_server_outside_the_keys_list() {
    let logs = FakeLogs::default();
    let state = state(FakeDeps::default(), logs, vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 403);
    assert_eq!(text_of(&detail_value(&reply), "error"), "access_denied");
    assert_eq!(
        state.logs.events(),
        vec![
            "call:failure:HTTPException",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
}

#[tokio::test]
async fn direct_call_reports_an_unknown_server() {
    let state = state(allow(&[]), FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s9")).await;
    assert_eq!(reply.status, 404);
    assert_eq!(text_of(&detail_value(&reply), "error"), "server_not_found");
}

#[tokio::test]
async fn direct_call_reports_an_ip_restricted_server() {
    let state = state(
        allow(&["s3"]),
        FakeLogs::default(),
        vec![server(RESTRICTED)],
    );
    let reply = respond(&state, &user_auth(), call("s3").peer("203.0.113.9")).await;
    assert_eq!(reply.status, 403);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "ip_filtering");
    assert!(text_of(&detail, "message").contains("203.0.113.9"));
}

#[tokio::test]
async fn direct_call_missing_env_vars_reply_has_the_412_shape() {
    let ports = FakeDeps {
        execute: ToolReply::Fail(ToolCallFailure::missing_user_env_vars(
            MCPMissingUserEnvVarsError {
                server_id: "s1".to_owned(),
                server_name: Some("alpha".to_owned()),
                missing: vec!["TOKEN".to_owned()],
                setup_url: "http://proxy/setup".to_owned(),
            },
        )),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 412);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "missing_user_env_vars");
    assert_eq!(text_of(&detail, "server_id"), "s1");
    assert_eq!(text_of(&detail, "server_name"), "alpha");
    assert_eq!(text_of(&detail, "setup_url"), "http://proxy/setup");
    assert_eq!(
        detail.get("missing"),
        Some(&JsonValue::Array(vec![JsonValue::String(
            "TOKEN".to_owned()
        )]))
    );
    assert_eq!(
        state.logs.events(),
        vec![
            "call:failure:MCPMissingUserEnvVarsError",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
}

#[tokio::test]
async fn direct_call_blocked_pii_reply_has_the_400_shape() {
    let ports = FakeDeps {
        execute: ToolReply::Fail(ToolCallFailure::BlockedPii(PiiBlock {
            error: "blocked_pii_entity",
            message: "blocked entity".to_owned(),
            entity_type: Some("EMAIL_ADDRESS".to_owned()),
            guardrail_name: Some("pii-guard".to_owned()),
        })),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 400);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "blocked_pii_entity");
    assert_eq!(text_of(&detail, "entity_type"), "EMAIL_ADDRESS");
    assert_eq!(
        state.logs.events(),
        vec![
            "call:failure:BlockedPiiEntityError",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
}

#[tokio::test]
async fn direct_call_guardrail_reply_has_the_400_shape() {
    let ports = FakeDeps {
        execute: ToolReply::Fail(ToolCallFailure::GuardrailRaised(GuardrailBlock {
            error: "guardrail_violation",
            message: "no".to_owned(),
            guardrail_name: Some("guard".to_owned()),
        })),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 400);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "guardrail_violation");
    assert_eq!(text_of(&detail, "guardrail_name"), "guard");
    assert_eq!(
        state.logs.events(),
        vec![
            "call:failure:GuardrailRaisedException",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
}

#[tokio::test]
async fn direct_call_upstream_auth_relays_the_challenge() {
    let ports = FakeDeps {
        execute: ToolReply::Fail(ToolCallFailure::UpstreamAuth(upstream_auth_error(
            401,
            Some("Bearer realm=\"up\""),
            "alpha",
        ))),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(
        &state,
        &user_auth(),
        call("s1").base_url("http://proxy:4000"),
    )
    .await;
    assert_eq!(reply.status, 401);
    assert_eq!(detail_text(&reply), "Unauthorized");
    assert_eq!(
        reply.headers.get("www-authenticate").map(String::as_str),
        Some("Bearer realm=\"up\"")
    );
    assert_eq!(
        state.logs.events(),
        vec!["call:failure:MCPUpstreamAuthError"]
    );
}

#[tokio::test]
async fn direct_call_upstream_auth_fabricates_the_well_known_challenge() {
    let ports = FakeDeps {
        execute: ToolReply::Fail(ToolCallFailure::UpstreamAuth(upstream_auth_error(
            401, None, "alpha",
        ))),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(
        &state,
        &user_auth(),
        call("s1")
            .base_url("http://proxy:4000")
            .original_path("/alpha/mcp"),
    )
    .await;
    assert_eq!(reply.status, 401);
    assert_eq!(
        reply.headers.get("www-authenticate").map(String::as_str),
        Some(
            "Bearer resource_metadata=\"http://proxy:4000/.well-known/oauth-protected-resource/alpha/mcp\""
        )
    );
}

#[tokio::test]
async fn direct_call_http_failure_keeps_its_status_and_headers() {
    let mut headers = BTreeMap::new();
    headers.insert("x-guard".to_owned(), "on".to_owned());
    let ports = FakeDeps {
        execute: ToolReply::Fail(ToolCallFailure::Http {
            status: 403,
            detail: JsonValue::String("no".to_owned()),
            headers,
        }),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 403);
    assert_eq!(reply.headers.get("x-guard").map(String::as_str), Some("on"));
}

#[tokio::test]
async fn direct_call_internal_failure_is_a_500() {
    let ports = FakeDeps {
        execute: ToolReply::Fail(ToolCallFailure::Internal {
            error_type: "ValueError".to_owned(),
            message: "boom".to_owned(),
        }),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 500);
    assert_eq!(
        text_of(&detail_value(&reply), "message"),
        "An unexpected error occurred: boom"
    );
    assert_eq!(
        state.logs.events(),
        vec![
            "call:failure:ValueError",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
}

#[tokio::test]
async fn direct_call_success_logging_guardrail_rejection_is_a_400() {
    let logs = FakeLogs::with_hook(HookReply::Guardrail);
    let state = state(allow(&["s1"]), logs, vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        text_of(&detail_value(&reply), "error"),
        "guardrail_violation"
    );
    assert_eq!(state.logs.events(), vec!["call:hook"]);
    assert!(
        state
            .logs
            .failure_log_data
            .lock()
            .expect("failure data")
            .is_empty()
    );
}

#[tokio::test]
async fn direct_call_success_logging_failure_is_suppressed() {
    let logs = FakeLogs::with_hook(HookReply::Failed);
    let state = state(allow(&["s1"]), logs, vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 200);
    assert_eq!(state.logs.events(), vec!["call:hook", "call:success"]);
}

#[tokio::test]
async fn direct_call_uses_the_users_oauth_credential_for_a_v1_server() {
    let ports = FakeDeps {
        credential: Some(credential("user-token")),
        ..allow(&["s4"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(OAUTH_V1)]);
    let reply = respond(
        &state,
        &user_auth(),
        call("s4").header("authorization", "Bearer caller"),
    )
    .await;
    assert_eq!(reply.status, 200);
    let executed = state.ports.executed.lock().expect("executed");
    assert_eq!(
        executed[0].headers.oauth2_headers,
        Some(BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer user-token".to_owned(),
        )]))
    );
}

#[tokio::test]
async fn direct_call_skips_user_oauth_without_a_user_id() {
    let ports = FakeDeps {
        credential: Some(credential("user-token")),
        ..allow(&["s4"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(OAUTH_V1)]);
    let reply = respond(
        &state,
        &auth(r#"{"user_id":""}"#),
        call("s4").header("authorization", "Bearer caller"),
    )
    .await;
    assert_eq!(reply.status, 200);
    let executed = state.ports.executed.lock().expect("executed");
    assert_eq!(executed[0].headers.oauth2_headers, None);
}

#[tokio::test]
async fn direct_call_suppresses_a_credential_read_failure() {
    let ports = FakeDeps {
        credential: Some(credential("user-token")),
        credential_error: Some(rest_error(500, "internal", "vault down")),
        ..allow(&["s4"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(OAUTH_V1)]);
    let reply = respond(&state, &user_auth(), call("s4")).await;
    assert_eq!(reply.status, 200);
    let executed = state.ports.executed.lock().expect("executed");
    assert_eq!(executed[0].headers.oauth2_headers, None);
}

#[tokio::test]
async fn direct_call_forwards_the_callers_oauth_for_a_passthrough_server() {
    let state = state(
        allow(&["s5"]),
        FakeLogs::default(),
        vec![server(PASSTHROUGH)],
    );
    let reply = respond(
        &state,
        &user_auth(),
        call("s5").header("authorization", "Bearer caller"),
    )
    .await;
    assert_eq!(reply.status, 200);
    let executed = state.ports.executed.lock().expect("executed");
    assert_eq!(
        executed[0].headers.oauth2_headers,
        Some(BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer caller".to_owned(),
        )]))
    );
}

#[tokio::test]
async fn direct_call_does_not_forward_oauth_for_a_plain_server() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(
        &state,
        &user_auth(),
        call("s1").header("authorization", "Bearer caller"),
    )
    .await;
    assert_eq!(reply.status, 200);
    let executed = state.ports.executed.lock().expect("executed");
    assert_eq!(executed[0].headers.oauth2_headers, None);
}

#[tokio::test]
async fn direct_call_ignores_a_client_supplied_auth_object_in_metadata() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(
        &state,
        &user_auth(),
        CallSpec::json(
            r#"{"name":"echo","server_id":"s1","metadata":{"user_api_key_auth":{"user_id":"mallory"}}}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, 200);
    let executed = state.ports.executed.lock().expect("executed");
    assert_eq!(executed[0].auth_user.as_deref(), Some("u1"));
}

#[tokio::test]
async fn direct_call_rejects_duplicate_authorization_headers() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(
        &state,
        &user_auth(),
        call("s1")
            .header("authorization", "Bearer one")
            .header("authorization", "Bearer two"),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(detail_text(&reply), DUPLICATE_AUTHORIZATION_DETAIL);
    assert!(state.logs.events().is_empty());
}

#[tokio::test]
async fn direct_call_validates_server_id_before_name() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), CallSpec::json(r#"{"name":"echo"}"#)).await;
    assert_eq!(reply.status, 400);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "missing_parameter");
    assert_eq!(
        text_of(&detail, "message"),
        "server_id is required in request body"
    );
}

#[tokio::test]
async fn direct_call_requires_a_tool_name() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let absent = respond(
        &state,
        &user_auth(),
        CallSpec::json(r#"{"server_id":"s1"}"#),
    )
    .await;
    assert_eq!(absent.status, 400);
    assert_eq!(
        text_of(&detail_value(&absent), "message"),
        "name is required in request body"
    );
    let empty = respond(
        &state,
        &user_auth(),
        CallSpec::json(r#"{"name":"","server_id":"s1"}"#),
    )
    .await;
    assert_eq!(empty.status, 400);
    assert_eq!(
        text_of(&detail_value(&empty), "message"),
        "name is required in request body"
    );
}

#[tokio::test]
async fn direct_call_rejects_a_non_string_name() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(
        &state,
        &user_auth(),
        CallSpec::json(r#"{"name":5,"server_id":"s1"}"#),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        detail_text(&reply),
        "the request field 'name' must be a string"
    );
}

#[tokio::test]
async fn direct_call_rejects_non_object_arguments() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(
        &state,
        &user_auth(),
        CallSpec::json(r#"{"name":"echo","server_id":"s1","arguments":5}"#),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        detail_text(&reply),
        "the request field 'arguments' must be a JSON object"
    );
}

#[tokio::test]
async fn direct_call_rejects_non_object_metadata_before_pre_call() {
    let pre_call = FakePreCall::passing();
    let state = state_with(
        allow(&["s1"]),
        FakeLogs::default(),
        vec![server(ALPHA)],
        Arc::clone(&pre_call),
    );
    let reply = respond(
        &state,
        &user_auth(),
        CallSpec::json(r#"{"name":"echo","server_id":"s1","metadata":5}"#),
    )
    .await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        detail_text(&reply),
        "the request field 'metadata' must be a JSON object"
    );
    assert!(pre_call.calls().is_empty());
    assert!(
        state
            .logs
            .failure_log_data
            .lock()
            .expect("failure data")
            .is_empty()
    );
}

#[tokio::test]
async fn direct_call_rejects_an_invalid_json_body() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), CallSpec::json("{")).await;
    assert_eq!(reply.status, 400);
    assert_eq!(detail_text(&reply), "the request body is not valid JSON");
}

#[tokio::test]
async fn direct_call_rejects_a_body_that_is_not_an_object() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), CallSpec::json("[]")).await;
    assert_eq!(reply.status, 400);
    assert_eq!(
        detail_text(&reply),
        "the request body must be a JSON object"
    );
}

#[tokio::test]
async fn direct_call_reports_a_acting_auth_failure_without_logging() {
    let ports = FakeDeps {
        acting_error: Some(rest_error(403, "access_denied", "no")),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 403);
    assert_eq!(text_of(&detail_value(&reply), "error"), "access_denied");
    assert!(
        state
            .logs
            .failure_log_data
            .lock()
            .expect("failure data")
            .is_empty()
    );
    assert!(state.logs.events().is_empty());
}

#[tokio::test]
async fn direct_call_reports_a_rejected_client_without_logging() {
    let ports = FakeDeps {
        reject: Some(rest_error(403, "ip_filtering", "no")),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 403);
    assert_eq!(text_of(&detail_value(&reply), "error"), "ip_filtering");
    assert!(state.logs.events().is_empty());
}

#[tokio::test]
async fn direct_call_allowed_servers_error_is_logged() {
    let ports = FakeDeps {
        allowed_error: Some(rest_error(500, "internal", "db down")),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let reply = respond(&state, &user_auth(), call("s1")).await;
    assert_eq!(reply.status, 500);
    assert_eq!(
        state.logs.events(),
        vec![
            "call:failure:HTTPException",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
}
