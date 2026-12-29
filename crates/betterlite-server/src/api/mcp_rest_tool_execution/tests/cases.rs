use std::collections::BTreeMap;
use std::error::Error as _;
use std::fs::read_to_string;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
use betterlite_mcp::rest_access::headers::extract_mcp_headers;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::env_vars::MCPMissingUserEnvVarsError;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use tokio::sync::RwLock;
use tracing::subscriber::set_default;

use crate::api::mcp_rest_tools::facts::RequestFacts;
use crate::guardrails::callback_caps::errors::{
    ModifiedResponseError, ProxyHookError, SensitiveRouteError,
};
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_execution::logging::{LogError, LogWindow};
use crate::mcp::ops_execution::types::RequestData;
use crate::pre_call::failure::PreCallFailure;

use super::super::failure::{GuardrailBlock, PiiBlock, ToolCallFailure};
use super::super::fields;
use super::super::logging::{safe_failure_logging, safe_success_logging};
use super::super::relay::relay_auth_exception;
use super::super::stamp::stamp_mcp_tool_metadata;
use super::support::{
    ALPHA, FakeLogs, RecordReply, call_log, detail_text, detail_value, error_result,
    proxy_exception, server, start_time, text_of, text_result, upstream_auth_error, user_auth,
};

fn facts(base_url: Option<&str>, request_path: &str) -> RequestFacts {
    let raw = RawHeaders::from_pairs(&[]).expect("empty headers");
    RequestFacts {
        root: None,
        mcp: extract_mcp_headers(&raw),
        raw,
        plain_headers: BTreeMap::new(),
        client_ip: None,
        base_url: base_url.map(str::to_owned),
        request_path: request_path.to_owned(),
    }
}

fn registry(servers: Vec<MCPServer>) -> Arc<RwLock<ServerRegistry>> {
    Arc::new(RwLock::new(ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        servers,
        Vec::new(),
    )))
}

#[tokio::test]
async fn stamp_by_server_id_writes_the_registered_name() {
    let logs = FakeLogs::default();
    stamp_mcp_tool_metadata(
        &registry(vec![server(ALPHA)]),
        call_log(&logs).as_ref(),
        "s1",
        "echo",
    )
    .await;
    let stamps = logs.stamps();
    assert_eq!(stamps.len(), 1);
    assert_eq!(stamps[0].name, "echo");
    assert_eq!(stamps[0].mcp_server_name, "alpha");
}

#[tokio::test]
async fn stamp_by_name_resolves_alias_and_server_name() {
    let logs = FakeLogs::default();
    stamp_mcp_tool_metadata(
        &registry(vec![server(ALPHA)]),
        call_log(&logs).as_ref(),
        "al",
        "echo",
    )
    .await;
    stamp_mcp_tool_metadata(
        &registry(vec![server(ALPHA)]),
        call_log(&logs).as_ref(),
        "alpha",
        "ping",
    )
    .await;
    let stamps = logs.stamps();
    assert_eq!(stamps.len(), 2);
    assert_eq!(stamps[0].mcp_server_name, "alpha");
    assert_eq!(stamps[1].mcp_server_name, "alpha");
    assert_eq!(stamps[1].name, "ping");
}

#[tokio::test]
async fn stamp_falls_back_to_the_requested_id() {
    let logs = FakeLogs::default();
    stamp_mcp_tool_metadata(
        &registry(vec![server(ALPHA)]),
        call_log(&logs).as_ref(),
        "missing",
        "echo",
    )
    .await;
    let stamps = logs.stamps();
    assert_eq!(stamps[0].mcp_server_name, "missing");
}

#[test]
fn relay_keeps_the_upstream_challenge() {
    let error = upstream_auth_error(401, Some("Bearer realm=\"up\""), "alpha");
    let exception = relay_auth_exception(
        &error,
        Some(&facts(Some("http://proxy:4000"), "/mcp-rest/tools/call")),
    );
    assert_eq!(exception.status_code, 401);
    assert_eq!(exception.detail, "Unauthorized");
    assert_eq!(
        exception
            .headers
            .get("www-authenticate")
            .map(String::as_str),
        Some("Bearer realm=\"up\"")
    );
}

#[test]
fn relay_fabricates_the_standard_resource_metadata_challenge() {
    let error = upstream_auth_error(401, None, "alpha");
    let exception = relay_auth_exception(
        &error,
        Some(&facts(Some("http://proxy:4000/"), "/mcp-rest/tools/call")),
    );
    assert_eq!(
        exception
            .headers
            .get("www-authenticate")
            .map(String::as_str),
        Some(
            "Bearer resource_metadata=\"http://proxy:4000/.well-known/oauth-protected-resource/mcp/alpha\""
        )
    );
}

#[test]
fn relay_fabricates_the_legacy_resource_metadata_challenge() {
    let error = upstream_auth_error(401, None, "alpha");
    let exception = relay_auth_exception(
        &error,
        Some(&facts(Some("http://proxy:4000"), "/alpha/mcp")),
    );
    assert_eq!(
        exception
            .headers
            .get("www-authenticate")
            .map(String::as_str),
        Some(
            "Bearer resource_metadata=\"http://proxy:4000/.well-known/oauth-protected-resource/alpha/mcp\""
        )
    );
}

#[test]
fn relay_skips_fabrication_without_a_base_url() {
    let error = upstream_auth_error(401, None, "alpha");
    let exception = relay_auth_exception(&error, Some(&facts(None, "/alpha/mcp")));
    assert_eq!(exception.detail, "Unauthorized");
    assert!(exception.headers.is_empty());
}

#[test]
fn relay_skips_fabrication_with_an_empty_base_url() {
    let error = upstream_auth_error(401, None, "alpha");
    let exception = relay_auth_exception(&error, Some(&facts(Some(""), "/alpha/mcp")));
    assert!(exception.headers.is_empty());
}

#[test]
fn relay_reports_forbidden_for_a_403_without_fabricating() {
    let error = upstream_auth_error(403, None, "alpha");
    let exception = relay_auth_exception(
        &error,
        Some(&facts(Some("http://proxy:4000"), "/mcp-rest/tools/call")),
    );
    assert_eq!(exception.status_code, 403);
    assert_eq!(exception.detail, "Forbidden");
    assert!(exception.headers.is_empty());
}

#[test]
fn relay_keeps_a_challenge_on_a_403_too() {
    let error = upstream_auth_error(403, Some("Bearer error=\"invalid_token\""), "alpha");
    let exception = relay_auth_exception(
        &error,
        Some(&facts(Some("http://proxy:4000"), "/mcp-rest/tools/call")),
    );
    assert_eq!(exception.status_code, 403);
    assert_eq!(
        exception
            .headers
            .get("www-authenticate")
            .map(String::as_str),
        Some("Bearer error=\"invalid_token\"")
    );
}

#[test]
fn relay_without_request_facts_has_no_challenge() {
    let error = upstream_auth_error(401, None, "alpha");
    let exception = relay_auth_exception(&error, None);
    assert_eq!(exception.status_code, 401);
    assert_eq!(exception.detail, "Unauthorized");
    assert!(exception.headers.is_empty());
}

#[test]
fn missing_env_vars_reply_carries_every_field() {
    let failure = ToolCallFailure::missing_user_env_vars(MCPMissingUserEnvVarsError {
        server_id: "s1".to_owned(),
        server_name: Some("alpha".to_owned()),
        missing: vec!["TOKEN".to_owned(), "URL".to_owned()],
        setup_url: "http://proxy/mcp/servers/s1/setup".to_owned(),
    });
    let reply = failure.reply(None);
    assert_eq!(reply.status, 412);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "missing_user_env_vars");
    assert_eq!(text_of(&detail, "server_id"), "s1");
    assert_eq!(text_of(&detail, "server_name"), "alpha");
    assert_eq!(
        text_of(&detail, "setup_url"),
        "http://proxy/mcp/servers/s1/setup"
    );
    assert_eq!(
        detail.get("missing"),
        Some(&JsonValue::Array(vec![
            JsonValue::String("TOKEN".to_owned()),
            JsonValue::String("URL".to_owned()),
        ]))
    );
    assert_eq!(
        failure.call_failure().error_type,
        "MCPMissingUserEnvVarsError"
    );
}

#[test]
fn missing_env_vars_without_a_server_name_keeps_the_null_field() {
    let failure = ToolCallFailure::missing_user_env_vars(MCPMissingUserEnvVarsError {
        server_id: "s1".to_owned(),
        server_name: None,
        missing: vec![],
        setup_url: "http://proxy/setup".to_owned(),
    });
    let detail = detail_value(&failure.reply(None));
    assert_eq!(detail.get("server_name"), Some(&JsonValue::Null));
}

#[test]
fn blocked_pii_reply_names_the_entity_and_guardrail() {
    let failure = ToolCallFailure::BlockedPii(PiiBlock {
        error: "blocked_pii_entity",
        message: "blocked entity".to_owned(),
        entity_type: Some("EMAIL_ADDRESS".to_owned()),
        guardrail_name: Some("pii-guard".to_owned()),
    });
    let reply = failure.reply(None);
    assert_eq!(reply.status, 400);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "blocked_pii_entity");
    assert_eq!(text_of(&detail, "entity_type"), "EMAIL_ADDRESS");
    assert_eq!(text_of(&detail, "guardrail_name"), "pii-guard");
    assert_eq!(failure.call_failure().error_type, "BlockedPiiEntityError");
}

#[test]
fn guardrail_and_modify_response_share_the_violation_shape() {
    let raised = ToolCallFailure::GuardrailRaised(GuardrailBlock {
        error: "guardrail_violation",
        message: "no".to_owned(),
        guardrail_name: Some("guard".to_owned()),
    });
    let modified = ToolCallFailure::ModifyResponse(GuardrailBlock {
        error: "guardrail_violation",
        message: "swapped".to_owned(),
        guardrail_name: None,
    });
    let raised_reply = raised.reply(None);
    assert_eq!(raised_reply.status, 400);
    assert_eq!(
        text_of(&detail_value(&raised_reply), "error"),
        "guardrail_violation"
    );
    let modified_reply = modified.reply(None);
    assert_eq!(modified_reply.status, 400);
    assert_eq!(
        text_of(&detail_value(&modified_reply), "error"),
        "guardrail_violation"
    );
}

#[test]
fn modify_response_carries_a_null_guardrail_name() {
    let failure = ToolCallFailure::ModifyResponse(GuardrailBlock {
        error: "guardrail_violation",
        message: "swapped".to_owned(),
        guardrail_name: None,
    });
    let detail = detail_value(&failure.reply(None));
    assert_eq!(detail.get("guardrail_name"), Some(&JsonValue::Null));
    assert_eq!(failure.call_failure().error_type, "ModifyResponseException");
}

#[test]
fn http_failure_keeps_status_detail_and_headers() {
    let detail: JsonValue =
        serde_json::from_str(r#"{"error":"access_denied","message":"no"}"#).expect("detail json");
    let mut headers = BTreeMap::new();
    headers.insert("x-guard".to_owned(), "on".to_owned());
    let failure = ToolCallFailure::Http {
        status: 403,
        detail,
        headers,
    };
    let reply = failure.reply(None);
    assert_eq!(reply.status, 403);
    assert_eq!(reply.headers.get("x-guard").map(String::as_str), Some("on"));
    let body = detail_value(&reply);
    assert_eq!(text_of(&body, "error"), "access_denied");
    assert_eq!(failure.call_failure().error_type, "HTTPException");
    assert_eq!(
        failure.call_failure().message,
        "{\"error\":\"access_denied\",\"message\":\"no\"}"
    );
}

#[test]
fn http_text_detail_is_the_failure_message() {
    let failure = ToolCallFailure::Http {
        status: 400,
        detail: JsonValue::String("bad request".to_owned()),
        headers: BTreeMap::new(),
    };
    assert_eq!(failure.call_failure().message, "bad request");
}

#[test]
fn internal_failure_wraps_the_message() {
    let failure = ToolCallFailure::Internal {
        error_type: "ValueError".to_owned(),
        message: "boom".to_owned(),
    };
    let reply = failure.reply(None);
    assert_eq!(reply.status, 500);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "internal_server_error");
    assert_eq!(
        text_of(&detail, "message"),
        "An unexpected error occurred: boom"
    );
    assert_eq!(failure.call_failure().error_type, "ValueError");
}

#[test]
fn serialization_failure_keeps_the_serde_source() {
    let error = serde_json::from_str::<JsonValue>("{").expect_err("invalid JSON");
    let text = error.to_string();
    let failure = ToolCallFailure::from(error);
    let reply = failure.reply(None);
    assert_eq!(reply.status, 500);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "internal_server_error");
    assert_eq!(
        text_of(&detail, "message"),
        format!("An unexpected error occurred: {text}")
    );
    assert_eq!(failure.call_failure().error_type, "SerializationError");
    let source = failure.source().expect("the serde source");
    let serde_error = source
        .downcast_ref::<Arc<serde_json::Error>>()
        .expect("the typed serde error");
    assert_eq!(serde_error.to_string(), text);
}

#[test]
fn parameter_failures_name_the_missing_field() {
    let reply = ToolCallFailure::missing_parameter("server_id").reply(None);
    assert_eq!(reply.status, 400);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "missing_parameter");
    assert_eq!(
        text_of(&detail, "message"),
        "server_id is required in request body"
    );
    assert_eq!(reply.headers.len(), 0);
}

#[test]
fn forbidden_failure_names_the_switched_off_permission() {
    let reply = ToolCallFailure::forbidden("mcp_tool_search").reply(None);
    assert_eq!(reply.status, 403);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "forbidden");
    assert_eq!(
        text_of(&detail, "message"),
        "mcp_tool_search requires mcp_tool_search_enabled on the key"
    );
}

#[test]
fn access_http_failure_maps_to_its_status_and_detail() {
    let failure = ToolCallFailure::from_access(RestAccessError::Http {
        status: 404,
        detail: RestDetail::ErrorMessage {
            error: "server_not_found".to_owned(),
            message: "MCP server 's9' was not found".to_owned(),
        },
    });
    let reply = failure.reply(None);
    assert_eq!(reply.status, 404);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "server_not_found");
}

#[test]
fn access_port_failure_maps_to_a_500() {
    let failure = ToolCallFailure::from_access(RestAccessError::Port("db down".to_owned()));
    let reply = failure.reply(None);
    assert_eq!(reply.status, 500);
    assert_eq!(failure.call_failure().error_type, "RestAccessError");
}

#[test]
fn pre_call_http_failure_maps_to_its_status_and_detail() {
    let failure = ToolCallFailure::from_pre_call(PreCallFailure::Http {
        status: 401,
        detail: JsonValue::String("invalid key".to_owned()),
    });
    let reply = failure.reply(None);
    assert_eq!(reply.status, 401);
    assert_eq!(detail_text(&reply), "invalid key");
}

#[test]
fn pre_call_proxy_exception_maps_to_a_500() {
    let exception = proxy_exception("routing broke", "RoutingError");
    let failure = ToolCallFailure::from_pre_call(PreCallFailure::Proxy(Box::new(exception)));
    let reply = failure.reply(None);
    assert_eq!(reply.status, 500);
    assert_eq!(failure.call_failure().error_type, "RoutingError");
}

#[test]
fn pre_call_rate_limit_keeps_its_headers() {
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: JsonValue::String("slow down".to_owned()),
        headers: Some(BTreeMap::from([(
            "retry-after".to_owned(),
            JsonValue::String("7".to_owned()),
        )])),
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .expect("rate limit error");
    let failure = ToolCallFailure::from_pre_call(PreCallFailure::RateLimited(Box::new(limited)));
    let reply = failure.reply(None);
    assert_eq!(reply.status, 429);
    assert_eq!(
        reply.headers.get("retry-after").map(String::as_str),
        Some("7")
    );
    assert_eq!(detail_text(&reply), "slow down");
}

#[test]
fn log_guardrail_error_keeps_its_exception_class() {
    let hook = ProxyHookError::GuardrailRaised {
        message: "blocked".to_owned(),
        guardrail_name: Some("guard".to_owned()),
        status: 400,
        blocked_content: true,
    };
    let failure = ToolCallFailure::from_log(LogError::Guardrail(hook));
    assert_eq!(
        failure.call_failure().error_type,
        "GuardrailRaisedException"
    );
    assert_eq!(failure.reply(None).status, 400);
}

#[test]
fn log_http_error_keeps_its_status() {
    let hook = ProxyHookError::Http {
        status: 502,
        detail: "upstream".to_owned(),
    };
    let failure = ToolCallFailure::from_log(LogError::Guardrail(hook));
    assert_eq!(failure.reply(None).status, 502);
    assert!(matches!(&failure, ToolCallFailure::Http {detail,..} if detail == "upstream"));
    assert_eq!(failure.call_failure().error_type, "HTTPException");
}

#[test]
fn log_cancelled_maps_to_the_internal_error() {
    let failure = ToolCallFailure::from_log(LogError::Cancelled);
    assert_eq!(failure.call_failure().error_type, "CancelledError");
    let reply = failure.reply(None);
    assert_eq!(reply.status, 500);
    assert_eq!(
        text_of(&detail_value(&reply), "message"),
        "An unexpected error occurred: the MCP tool call was cancelled"
    );
}

#[test]
fn log_failed_maps_to_the_logging_error() {
    let failure = ToolCallFailure::from_log(LogError::Failed("sink down".to_owned()));
    assert_eq!(failure.call_failure().error_type, "MCPLoggingError");
    assert_eq!(failure.call_failure().message, "sink down");
}

#[test]
fn failure_logging_uses_info_and_error_levels() {
    let log = tempfile::NamedTempFile::new().expect("the log file opens");
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().expect("the log file reopens")))
        .finish();
    let guard = set_default(subscriber);
    ToolCallFailure::missing_user_env_vars(MCPMissingUserEnvVarsError {
        server_id: "s1".to_owned(),
        server_name: None,
        missing: vec!["TOKEN".to_owned()],
        setup_url: "http://proxy/setup".to_owned(),
    })
    .log();
    ToolCallFailure::Http {
        status: 400,
        detail: JsonValue::String("bad key".to_owned()),
        headers: BTreeMap::new(),
    }
    .log();
    drop(guard);
    let output = read_to_string(log.path()).expect("the log file reads");
    assert!(
        output.contains("INFO ") && output.contains("MCPMissingUserEnvVarsError in MCP tool call"),
        "{output}"
    );
    assert!(
        output.contains("ERROR ") && output.contains("HTTPException in MCP tool call: bad key"),
        "{output}"
    );
}

#[test]
fn hook_proxy_exception_and_sensitive_route_are_internal() {
    let exception = proxy_exception("guardrail failed", "GuardrailFailure");
    let proxy_failure = ToolCallFailure::from(ProxyHookError::Proxy(Box::new(exception)));
    assert_eq!(proxy_failure.call_failure().error_type, "GuardrailFailure");
    let route_failure = ToolCallFailure::from(ProxyHookError::SensitiveDataRoute(Box::new(
        SensitiveRouteError {
            session_id: "sess".to_owned(),
            route_to_model: "safe-model".to_owned(),
            guardrail_name: Some("guard".to_owned()),
            sticky_session_routing: false,
            detection_info: BTreeMap::new(),
        },
    )));
    assert_eq!(
        route_failure.call_failure().error_type,
        "SensitiveDataRouteException"
    );
    let rejected_failure = ToolCallFailure::from(ProxyHookError::RejectedRequest {
        message: "no model".to_owned(),
        model: "m".to_owned(),
    });
    assert_eq!(
        rejected_failure.call_failure().error_type,
        "RejectedRequest"
    );
    let other_failure = ToolCallFailure::from(ProxyHookError::Other("odd".to_owned()));
    assert_eq!(other_failure.call_failure().error_type, "Exception");
    assert_eq!(other_failure.call_failure().message, "odd");
    let provider_failure = ToolCallFailure::from(ProxyHookError::Provider {
        status: 429,
        message: "rate limited".to_owned(),
    });
    assert_eq!(provider_failure.call_failure().error_type, "Exception");
}

#[test]
fn hook_modify_response_uses_the_guardrail_shape() {
    let failure = ToolCallFailure::from(ProxyHookError::ModifyResponse(Box::new(
        ModifiedResponseError {
            message: "replaced".to_owned(),
            model: "m".to_owned(),
            guardrail_name: Some("rewriter".to_owned()),
            detection_info: BTreeMap::new(),
            original_response: None,
        },
    )));
    let reply = failure.reply(None);
    assert_eq!(reply.status, 400);
    let detail = detail_value(&reply);
    assert_eq!(text_of(&detail, "error"), "guardrail_violation");
    assert_eq!(failure.call_failure().error_type, "ModifyResponseException");
}

#[test]
fn body_text_reads_absent_null_and_present_strings() {
    let mut body = JsonMap::new();
    assert_eq!(fields::body_text(&body, "name").expect("absent"), None);
    body.insert("name".to_owned(), JsonValue::Null);
    assert_eq!(fields::body_text(&body, "name").expect("null"), None);
    body.insert("name".to_owned(), JsonValue::String("echo".to_owned()));
    assert_eq!(
        fields::body_text(&body, "name").expect("text"),
        Some("echo")
    );
}

#[test]
fn body_text_rejects_a_non_string_naming_the_field() {
    let mut body = JsonMap::new();
    body.insert("name".to_owned(), JsonValue::from(7_i64));
    let failure = fields::body_text(&body, "name").expect_err("number");
    let reply = failure.reply(None);
    assert_eq!(reply.status, 400);
    assert_eq!(
        detail_text(&reply),
        "the request field 'name' must be a string"
    );
}

#[test]
fn body_arguments_default_to_an_empty_map_and_reject_non_objects() {
    let mut body = JsonMap::new();
    assert!(fields::body_arguments(&body).expect("absent").is_empty());
    body.insert("arguments".to_owned(), JsonValue::Null);
    assert!(fields::body_arguments(&body).expect("null").is_empty());
    body.insert(
        "arguments".to_owned(),
        serde_json::from_str(r#"{"q":"x"}"#).expect("arguments"),
    );
    let arguments = fields::body_arguments(&body).expect("object");
    assert_eq!(arguments.get("q"), Some(&Json::Text("x".to_owned())));
    body.insert("arguments".to_owned(), JsonValue::from(1_i64));
    let failure = fields::body_arguments(&body).expect_err("number");
    assert_eq!(
        detail_text(&failure.reply(None)),
        "the request field 'arguments' must be a JSON object"
    );
}

#[test]
fn merge_model_group_creates_and_extends_metadata() {
    let mut body = JsonMap::new();
    fields::merge_model_group(&mut body, "echo").expect("absent metadata");
    let metadata = body
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("metadata");
    assert_eq!(
        metadata.get("model_group"),
        Some(&JsonValue::String("MCP: echo".to_owned()))
    );

    let mut existing: JsonMap =
        serde_json::from_str(r#"{"metadata":{"trace":"t1","model_group":"old"}}"#).expect("body");
    fields::merge_model_group(&mut existing, "ping").expect("existing metadata");
    let existing_metadata = existing
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("metadata");
    assert_eq!(
        existing_metadata.get("trace"),
        Some(&JsonValue::String("t1".to_owned()))
    );
    assert_eq!(
        existing_metadata.get("model_group"),
        Some(&JsonValue::String("MCP: ping".to_owned()))
    );
}

#[test]
fn merge_model_group_rejects_a_non_object_metadata() {
    let mut body: JsonMap = serde_json::from_str(r#"{"metadata":["bad"]}"#).expect("body");
    let failure = fields::merge_model_group(&mut body, "echo").expect_err("array");
    assert_eq!(
        detail_text(&failure.reply(None)),
        "the request field 'metadata' must be a JSON object"
    );
}

#[test]
fn optional_text_and_nested_arguments_read_the_virtual_call_shape() {
    let arguments: ToolArguments =
        serde_json::from_str(r#"{"tool_name":"echo","arguments":{"a":1},"query":null}"#)
            .expect("arguments");
    assert_eq!(
        fields::optional_text(&arguments, "tool_name").expect("tool"),
        Some("echo")
    );
    assert_eq!(
        fields::optional_text(&arguments, "query").expect("query"),
        None
    );
    let nested = fields::nested_arguments(&arguments).expect("nested");
    assert!(nested.contains_key("a"));

    let wrong: ToolArguments = serde_json::from_str(r#"{"tool_name":5}"#).expect("arguments");
    let text_failure = fields::optional_text(&wrong, "tool_name").expect_err("number");
    assert_eq!(
        detail_text(&text_failure.reply(None)),
        "the request field 'tool_name' must be a string"
    );
    let wrong_arguments: ToolArguments =
        serde_json::from_str(r#"{"arguments":"no"}"#).expect("arguments");
    let nested_failure = fields::nested_arguments(&wrong_arguments).expect_err("string");
    assert_eq!(
        detail_text(&nested_failure.reply(None)),
        "the request field 'arguments' must be a JSON object"
    );
}

fn window() -> LogWindow {
    LogWindow {
        start: start_time(),
        end: start_time(),
    }
}

fn request_data() -> RequestData {
    let mut data = RequestData::new();
    data.insert("model".to_owned(), Json::Text("MCP: echo".to_owned()));
    data.insert(
        "mcp_auth_header".to_owned(),
        Json::Text("secret".to_owned()),
    );
    data
}

#[tokio::test]
async fn safe_success_logging_returns_the_rewritten_result() {
    let logs = FakeLogs::with_hook(super::support::HookReply::Rewrite);
    let log = call_log(&logs);
    let auth = user_auth();
    let data = request_data();
    let result = safe_success_logging(
        log.as_ref(),
        text_result("ok"),
        window(),
        Some(&auth),
        &data,
    )
    .await
    .expect("result");
    assert_eq!(result, text_result("rewritten"));
    assert_eq!(logs.events(), vec!["call:hook", "call:success"]);
}

#[tokio::test]
async fn safe_success_logging_suppresses_a_failed_hook() {
    let logs = FakeLogs::with_hook(super::support::HookReply::Failed);
    let log = call_log(&logs);
    let auth = user_auth();
    let data = request_data();
    let result = safe_success_logging(
        log.as_ref(),
        text_result("ok"),
        window(),
        Some(&auth),
        &data,
    )
    .await
    .expect("result");
    assert_eq!(result, text_result("ok"));
    assert_eq!(logs.events(), vec!["call:hook", "call:success"]);
}

#[tokio::test]
async fn safe_success_logging_reraises_a_guardrail_rejection() {
    let logs = FakeLogs::with_hook(super::support::HookReply::Guardrail);
    let log = call_log(&logs);
    let auth = user_auth();
    let data = request_data();
    let failure = safe_success_logging(
        log.as_ref(),
        text_result("ok"),
        window(),
        Some(&auth),
        &data,
    )
    .await
    .expect_err("guardrail");
    assert_eq!(
        failure.call_failure().error_type,
        "GuardrailRaisedException"
    );
    assert_eq!(failure.reply(None).status, 400);
}

#[tokio::test]
async fn safe_success_logging_reraises_a_cancellation() {
    let logs = FakeLogs::with_hook(super::support::HookReply::Cancelled);
    let log = call_log(&logs);
    let auth = user_auth();
    let data = request_data();
    let failure = safe_success_logging(
        log.as_ref(),
        text_result("ok"),
        window(),
        Some(&auth),
        &data,
    )
    .await
    .expect_err("cancel");
    assert_eq!(failure.call_failure().error_type, "CancelledError");
}

#[tokio::test]
async fn safe_success_logging_records_an_iserror_result_as_a_failure_row() {
    let logs = FakeLogs::default();
    let log = call_log(&logs);
    let auth = user_auth();
    let data = request_data();
    let result = safe_success_logging(
        log.as_ref(),
        error_result("tool failed"),
        window(),
        Some(&auth),
        &data,
    )
    .await
    .expect("result");
    assert_eq!(result, error_result("tool failed"));
    assert_eq!(
        logs.events(),
        vec![
            "call:hook",
            "call:suppress",
            "call:failure:MCPToolResultError",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
    let hook_data = logs
        .failure_hook_data
        .lock()
        .expect("hook data")
        .first()
        .cloned()
        .expect("a hook call");
    assert!(!hook_data.contains_key("mcp_auth_header"));
    assert!(hook_data.contains_key("model"));
}

#[tokio::test]
async fn safe_success_logging_skips_the_failure_hook_without_auth() {
    let logs = FakeLogs::default();
    let log = call_log(&logs);
    let data = request_data();
    let result = safe_success_logging(log.as_ref(), error_result("no"), window(), None, &data)
        .await
        .expect("result");
    assert_eq!(result, error_result("no"));
    assert_eq!(
        logs.events(),
        vec![
            "call:hook",
            "call:suppress",
            "call:failure:MCPToolResultError",
        ]
    );
}

#[tokio::test]
async fn safe_success_logging_keeps_the_result_when_the_record_fails() {
    let logs = FakeLogs {
        record: RecordReply::Failed,
        // ast-grep-ignore: no-default-struct-update - the fixture fails only the record sink
        ..FakeLogs::default()
    };
    let log = call_log(&logs);
    let auth = user_auth();
    let data = request_data();
    let result = safe_success_logging(
        log.as_ref(),
        text_result("ok"),
        window(),
        Some(&auth),
        &data,
    )
    .await
    .expect("result");
    assert_eq!(result, text_result("ok"));
}

#[tokio::test]
async fn failure_logging_writes_the_row_before_the_hook() {
    let logs = FakeLogs::default();
    let log = call_log(&logs);
    let auth = user_auth();
    let data = request_data();
    let failure = ToolCallFailure::Internal {
        error_type: "ValueError".to_owned(),
        message: "boom".to_owned(),
    };
    safe_failure_logging(log.as_ref(), &failure, window(), Some(&auth), &data).await;
    assert_eq!(
        logs.events(),
        vec![
            "call:failure:ValueError",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
    assert_eq!(
        logs.failure_auth.lock().expect("auth").first().cloned(),
        Some(Some("u1".to_owned()))
    );
}

#[tokio::test]
async fn failure_logging_skips_the_hook_for_an_upstream_auth_error() {
    let logs = FakeLogs::default();
    let log = call_log(&logs);
    let auth = user_auth();
    let data = request_data();
    let failure = ToolCallFailure::UpstreamAuth(upstream_auth_error(401, None, "alpha"));
    safe_failure_logging(log.as_ref(), &failure, window(), Some(&auth), &data).await;
    assert_eq!(logs.events(), vec!["call:failure:MCPUpstreamAuthError"]);
}

#[tokio::test]
async fn failure_logging_suppresses_logging_errors() {
    let logs = FakeLogs {
        record: RecordReply::Failed,
        failure_hook: super::support::FailureHookReply::Failed,
        // ast-grep-ignore: no-default-struct-update - the fixture fails only the logging sinks
        ..FakeLogs::default()
    };
    let log = call_log(&logs);
    let auth = user_auth();
    let data = request_data();
    let failure = ToolCallFailure::Internal {
        error_type: "ValueError".to_owned(),
        message: "boom".to_owned(),
    };
    safe_failure_logging(log.as_ref(), &failure, window(), Some(&auth), &data).await;
    assert_eq!(
        logs.events(),
        vec![
            "call:failure:ValueError",
            "call:post_call_failure:/mcp/call_tool",
        ]
    );
}
