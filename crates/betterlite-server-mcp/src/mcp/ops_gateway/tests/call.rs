use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::{
    CallToolResult, ContentBlock, TextContent, ToolCallResult,
};
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::wire_compat::contracts::AuthorizedToolCall;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;
use chrono::{DateTime, Utc};
use rstest::rstest;
use secrecy::SecretString;

use super::fake::{self, Call, Credential, Fake, Forwarded, Progress, Script};
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_execution::types::RequestData;
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::{AuthorizedCall, CallToolParams, GatewayOperation};
use crate::mcp::ops_gateway::results::GatewayResult;
use crate::mcp::upstream_auth::Headers;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

fn tool_arguments(json: &str) -> ToolArguments {
    serde_json::from_str(json).unwrap()
}

fn tool_text(result: &GatewayResult) -> (String, bool) {
    match result {
        GatewayResult::ToolCall(ToolCallResult::Complete(complete)) => {
            let text = match complete.content.first() {
                Some(ContentBlock::Text(block)) => block.text.clone(),
                Some(
                    ContentBlock::Image(_)
                    | ContentBlock::Audio(_)
                    | ContentBlock::ResourceLink(_)
                    | ContentBlock::Resource(_),
                )
                | None => String::new(),
            };
            (text, complete.is_error)
        }
        GatewayResult::ToolCall(ToolCallResult::InputRequired(_))
        | GatewayResult::Discover(_)
        | GatewayResult::ListTools(_)
        | GatewayResult::ListPrompts(_)
        | GatewayResult::GetPrompt(_)
        | GatewayResult::ListResources(_)
        | GatewayResult::ListResourceTemplates(_)
        | GatewayResult::ReadResource(_) => (String::new(), false),
    }
}

fn params(name: &str, arguments: Option<ToolArguments>) -> CallToolParams {
    CallToolParams {
        name: name.to_owned(),
        arguments,
    }
}

pub(super) fn authenticated_context(server: &str, wire_compat: WireCompat) -> OperationContext {
    let mut context = fake::context();
    context.wire_compat = wire_compat;
    context.user_api_key_auth = Some(fake::auth(r#"{"token":"key"}"#));
    context.mcp_auth_header = Some(SecretString::from("token"));
    context.mcp_server_auth_headers = Some(ServerAuthHeaders::from([(
        server.to_owned(),
        BTreeMap::from([("X-Key".to_owned(), SecretString::from("per-server"))]),
    )]));
    context.oauth2_headers = Some(Headers::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer oauth"),
    )]));
    context.raw_headers = vec![(
        "x-litellm-trace-id".to_owned(),
        SecretString::from("trace-9"),
    )];
    context.client_ip = Some("10.0.0.7".to_owned());
    context
}

fn assert_forwarded(forwarded: &Forwarded) {
    assert_eq!(
        forwarded,
        &Forwarded {
            credentials: vec![
                Credential::Auth,
                Credential::Token,
                Credential::ServerHeaders,
                Credential::Oauth,
            ],
            raw_headers: 1,
            client_ip: Some("10.0.0.7".to_owned()),
        }
    );
}

async fn call_failure(error: GatewayError) -> (String, bool) {
    let script = Script {
        call_tool: Err(error),
        call_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments("{}")))),
            &fake::context(),
        )
        .await
        .unwrap();
    tool_text(&result)
}

#[tokio::test]
async fn call_tool_returns_the_backend_tool_result() {
    let script = Script {
        call_tool: Ok(fake::text_tool_result("hello")),
        call_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments(r#"{"x":1}"#)))),
            &fake::context(),
        )
        .await
        .unwrap();
    assert_eq!(tool_text(&result), ("hello".to_owned(), false));
}

#[tokio::test]
async fn call_tool_passes_the_resolved_servers_to_the_backend() {
    let script = Script {
        call_scope: Ok(vec![fake::server("srv-1")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.mcp_servers = Some(vec!["srv-1".to_owned()]);
    let result = operations
        .execute(
            GatewayOperation::CallTool(params("srv-1-echo", Some(tool_arguments(r#"{"x":1}"#)))),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(tool_text(&result), ("called".to_owned(), false));
    let calls = fake.calls();
    assert_eq!(
        calls[1],
        Call::Scoped {
            names: Some(vec!["srv-1".to_owned()]),
            forwarded: Forwarded::default(),
        }
    );
    assert_eq!(
        calls[2],
        Call::ToolInvoke {
            name: "srv-1-echo".to_owned(),
            arguments: Some(tool_arguments(r#"{"x":1}"#)),
            servers: vec!["srv-1".to_owned()],
            request_data: RequestData::new(),
            wire_compat: WireCompat::Legacy,
            progress: false,
            forwarded: Forwarded::default(),
        }
    );
    assert_eq!(calls.len(), 3);
}

#[tokio::test]
async fn call_tool_forwards_the_request_credentials_to_the_virtual_dispatch() {
    let script = Script {
        call_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments("{}")))),
            &authenticated_context("srv", WireCompat::Legacy),
        )
        .await
        .unwrap();
    let calls = fake.calls();
    let Call::Virtual { forwarded, .. } = &calls[0] else {
        panic!("expected the virtual dispatch")
    };
    assert_eq!(
        forwarded,
        &Forwarded {
            credentials: vec![Credential::Auth],
            raw_headers: 1,
            client_ip: Some("10.0.0.7".to_owned()),
        }
    );
}

#[tokio::test]
async fn call_tool_forwards_the_request_credentials_to_the_backend() {
    let script = Script {
        call_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments("{}")))),
            &authenticated_context("srv", WireCompat::Legacy),
        )
        .await
        .unwrap();
    let calls = fake.calls();
    let Call::ToolInvoke { forwarded, .. } = &calls[3] else {
        panic!("expected the backend tool call")
    };
    assert_forwarded(forwarded);
}

#[tokio::test]
async fn call_tool_returns_a_virtual_reply_before_resolving_servers() {
    let reply = CallToolResult {
        content: vec![ContentBlock::Text(TextContent {
            text: "virtual".to_owned(),
            extra: Object::new(),
        })],
        is_error: false,
        structured_content: None,
        meta: None,
    };
    let script = Script {
        virtual_reply: Ok(Some(reply)),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments(r#"{"x":1}"#)))),
            &fake::context(),
        )
        .await
        .unwrap();
    assert_eq!(tool_text(&result), ("virtual".to_owned(), false));
    assert_eq!(
        fake.calls(),
        vec![Call::Virtual {
            name: "echo".to_owned(),
            arguments: Some(tool_arguments(r#"{"x":1}"#)),
            proxy_mode: false,
            forwarded: Forwarded::default(),
        }]
    );
}

#[tokio::test]
async fn call_tool_formats_a_virtual_dispatch_failure() {
    let script = Script {
        virtual_reply: Err(GatewayError::Http {
            status: 403,
            detail: JsonValue::String("proxy only".to_owned()),
        }),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments("{}")))),
            &fake::context(),
        )
        .await
        .unwrap();
    assert_eq!(tool_text(&result), ("Error: proxy only".to_owned(), true));
    assert_eq!(fake.calls().len(), 1);
}

#[tokio::test]
async fn call_tool_skips_server_resolution_when_arguments_are_missing() {
    let script = Script {
        call_tool: Err(GatewayError::Http {
            status: 400,
            detail: JsonValue::String("Request arguments are required".to_owned()),
        }),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.mcp_servers = Some(vec!["srv".to_owned()]);
    let result = operations
        .execute(GatewayOperation::CallTool(params("echo", None)), &context)
        .await
        .unwrap();
    assert_eq!(
        tool_text(&result),
        ("Error: Request arguments are required".to_owned(), true)
    );
    assert_eq!(
        fake.calls(),
        vec![
            Call::Virtual {
                name: "echo".to_owned(),
                arguments: None,
                proxy_mode: false,
                forwarded: Forwarded::default(),
            },
            Call::ToolInvoke {
                name: "echo".to_owned(),
                arguments: None,
                servers: Vec::new(),
                request_data: RequestData::new(),
                wire_compat: WireCompat::Legacy,
                progress: false,
                forwarded: Forwarded::default(),
            },
        ]
    );
}

#[tokio::test]
async fn call_tool_asks_for_the_scoped_denial_when_requested_servers_resolve_to_none() {
    let denial = "The key is not allowed to access the requested MCP servers: ghost";
    let script = Script {
        denial: GatewayError::Http {
            status: 403,
            detail: JsonValue::String(denial.to_owned()),
        },
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.mcp_servers = Some(vec!["ghost".to_owned()]);
    let result = operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments("{}")))),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(tool_text(&result), (format!("Error: {denial}"), true));
    let calls = fake.calls();
    assert_eq!(
        calls[1],
        Call::Scoped {
            names: Some(vec!["ghost".to_owned()]),
            forwarded: Forwarded::default(),
        }
    );
    assert_eq!(
        calls[2],
        Call::Denial {
            names: Some(vec!["ghost".to_owned()]),
            forwarded: Forwarded::default(),
        }
    );
    assert_eq!(calls.len(), 3);
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(Vec::new()))]
#[tokio::test]
async fn call_tool_refuses_an_unscoped_key_without_a_requested_name_list(
    #[case] requested: Option<Vec<String>>,
) {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.mcp_servers = requested;
    let result = operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments("{}")))),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(
        tool_text(&result),
        (
            "Error: User not allowed to call this tool.".to_owned(),
            true
        )
    );
    assert!(
        !fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Denial { .. }))
    );
}

#[tokio::test]
async fn call_tool_formats_a_resolution_failure() {
    let script = Script {
        call_scope: Err(GatewayError::Http {
            status: 500,
            detail: JsonValue::String("lookup failed".to_owned()),
        }),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments("{}")))),
            &fake::context(),
        )
        .await
        .unwrap();
    assert_eq!(
        tool_text(&result),
        ("Error: lookup failed".to_owned(), true)
    );
}

#[tokio::test]
async fn call_tool_logs_the_chain_id_and_never_the_bound_parameters() {
    let script = Script {
        call_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.raw_headers = vec![(
        "x-litellm-trace-id".to_owned(),
        SecretString::from("trace-9"),
    )];
    operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments(r#"{"x":1}"#)))),
            &context,
        )
        .await
        .unwrap();
    let calls = fake.calls();
    let Call::ToolInvoke {
        request_data,
        wire_compat,
        ..
    } = &calls[2]
    else {
        panic!("expected the backend tool call")
    };
    assert_eq!(
        request_data.get("litellm_trace_id"),
        Some(&Json::Text("trace-9".to_owned()))
    );
    assert_eq!(
        request_data.get("litellm_session_id"),
        Some(&Json::Text("trace-9".to_owned()))
    );
    assert_eq!(request_data.len(), 2);
    assert_eq!(*wire_compat, WireCompat::Legacy);
    assert!(!calls.iter().any(|call| matches!(call, Call::Enrich { .. })));
}

async fn run_enriched_call() -> Vec<Call> {
    let mut enriched = RequestData::new();
    enriched.insert("team_id".to_owned(), Json::Text("team-1".to_owned()));
    enriched.insert("name".to_owned(), Json::Text("spoofed".to_owned()));
    let script = Script {
        enriched: Some(enriched),
        call_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.user_api_key_auth = Some(fake::auth(r#"{"token":"key"}"#));
    context.raw_headers = vec![(
        "x-litellm-trace-id".to_owned(),
        SecretString::from("trace-9"),
    )];
    context.client_ip = Some("10.0.0.8".to_owned());
    operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments("{}")))),
            &context,
        )
        .await
        .unwrap();
    fake.calls()
}

#[tokio::test]
async fn call_tool_enriches_the_logging_body_only_with_an_authenticated_key() {
    let calls = run_enriched_call().await;
    let Call::Enrich { body, forwarded } = &calls[1] else {
        panic!("expected the logging enrichment")
    };
    assert_eq!(
        forwarded,
        &Forwarded {
            credentials: vec![Credential::Auth],
            raw_headers: 1,
            client_ip: Some("10.0.0.8".to_owned()),
        }
    );
    assert_eq!(body.get("name"), Some(&Json::Text("echo".to_owned())));
    assert!(body.contains_key("arguments"));
    assert_eq!(
        body.get("litellm_trace_id"),
        Some(&Json::Text("trace-9".to_owned()))
    );
}

#[tokio::test]
async fn call_tool_logs_the_enriched_body_without_the_bound_parameters() {
    let calls = run_enriched_call().await;
    let Call::ToolInvoke { request_data, .. } = &calls[3] else {
        panic!("expected the backend tool call")
    };
    assert_eq!(
        request_data.get("team_id"),
        Some(&Json::Text("team-1".to_owned()))
    );
    assert_eq!(
        request_data.get("litellm_trace_id"),
        Some(&Json::Text("trace-9".to_owned()))
    );
    assert!(!request_data.contains_key("name"));
    assert!(!request_data.contains_key("arguments"));
}

#[tokio::test]
async fn call_tool_formats_an_enrichment_failure() {
    let script = Script {
        enrich_error: Some(GatewayError::Other {
            error_type: "MCPError".to_owned(),
            message: "enrich failed".to_owned(),
        }),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.user_api_key_auth = Some(fake::auth(r#"{"token":"key"}"#));
    let result = operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments("{}")))),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(
        tool_text(&result),
        ("Error: enrich failed".to_owned(), true)
    );
    assert!(
        !fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::ToolInvoke { .. }))
    );
}

#[tokio::test]
async fn call_tool_forwards_the_gateway_host_progress_callback() {
    let progress = Progress::default();
    let script = Script {
        call_scope: Ok(vec![fake::server("srv")]),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations =
        fake::operations(&fake).with_host_progress_callback(Arc::new(progress.clone()));
    operations
        .execute(
            GatewayOperation::CallTool(params("echo", Some(tool_arguments("{}")))),
            &fake::context(),
        )
        .await
        .unwrap();
    assert_eq!(progress.seen(), vec![(0.5_f64, Some(1.0_f64))]);
    let calls = fake.calls();
    let Call::ToolInvoke {
        progress: heard, ..
    } = &calls[2]
    else {
        panic!("expected the backend tool call")
    };
    assert!(*heard);
}

#[rstest]
#[case::missing_env(
    GatewayError::Other {
        error_type: "MCPMissingUserEnvVarsError".to_owned(),
        message: "missing env: TOKEN".to_owned(),
    },
    "missing env: TOKEN"
)]
#[case::blocked_pii(
    GatewayError::Guardrail(ProxyHookError::GuardrailRaised {
        message: "Blocked entity detected: EMAIL".to_owned(),
        guardrail_name: None,
        status: 400,
        blocked_content: false,
    }),
    "Error: Blocked PII entity detected - Blocked entity detected: EMAIL"
)]
#[case::guardrail_violation(
    GatewayError::Guardrail(ProxyHookError::GuardrailRaised {
        message: "no emails".to_owned(),
        guardrail_name: None,
        status: 400,
        blocked_content: false,
    }),
    "Error: Guardrail violation - no emails"
)]
#[case::guardrail_http(
    GatewayError::Guardrail(ProxyHookError::Http {
        status: 400,
        detail: "blocked".to_owned(),
    }),
    "Error: blocked"
)]
#[case::guardrail_other(
    GatewayError::Guardrail(ProxyHookError::Other("guard failed".to_owned())),
    "Error: guard failed"
)]
#[case::http_text(
    GatewayError::Http {
        status: 403,
        detail: JsonValue::String("denied".to_owned()),
    },
    "Error: denied"
)]
#[case::http_error_detail(
    GatewayError::Http {
        status: 400,
        detail: serde_json::from_str(r#"{"error":"bad input"}"#).unwrap(),
    },
    "Error: bad input"
)]
#[case::upstream_auth(
    GatewayError::UpstreamAuth(UpstreamAuthError{status_code:401,www_authenticate:None,server_name:String::new()}),
    "Error: upstream authentication required (HTTP 401)"
)]
#[case::protocol_error(
    GatewayError::Mcp {
        code: -32600,
        message: "invalid".to_owned(),
    },
    "Error: invalid"
)]
#[case::generic_other(
    GatewayError::Other {
        error_type: "MCPError".to_owned(),
        message: "boom".to_owned(),
    },
    "Error: boom"
)]
#[tokio::test]
async fn call_tool_formats_each_failure_class_the_way_litellm_does(
    #[case] error: GatewayError,
    #[case] expected: &str,
) {
    assert_eq!(call_failure(error).await, (expected.to_owned(), true));
}

fn authorized_wire(start: DateTime<Utc>, callback: Progress) -> AuthorizedToolCall<Progress> {
    let arguments: Object = serde_json::from_str(r#"{"x":1}"#).unwrap();
    let guardrail: Object = serde_json::from_str(r#"{"model":"gpt-4o"}"#).unwrap();
    let logging: Object = serde_json::from_str(r#"{"requested_server_id":"srv-1"}"#).unwrap();
    AuthorizedToolCall {
        name: "echo".to_owned(),
        arguments,
        allowed_mcp_servers: vec![fake::server("srv-1")],
        start_time: start,
        host_progress_callback: Some(callback),
        guardrail_context: Some(guardrail),
        logging_data: logging,
    }
}

fn assert_executed(fake: &Fake, start: &DateTime<Utc>, call_progress: &Progress, host: &Progress) {
    let calls = fake.calls();
    let Call::ExecuteTool {
        name,
        servers,
        requested_server_id,
        guardrail,
        request_data,
        wire_compat,
        start_time,
        progress,
        forwarded,
    } = &calls[0]
    else {
        panic!("expected the backend execution")
    };
    assert_eq!(name, "echo");
    assert_eq!(servers, &["srv-1".to_owned()]);
    assert_eq!(requested_server_id.as_deref(), Some("srv-1"));
    assert!(*guardrail);
    assert_eq!(
        request_data.get("requested_server_id"),
        Some(&Json::Text("srv-1".to_owned()))
    );
    assert_eq!(*wire_compat, WireCompat::Modern);
    assert_eq!(*start_time, start.fixed_offset());
    assert!(*progress);
    assert_forwarded(forwarded);
    assert_eq!(call_progress.seen(), vec![(0.25_f64, None)]);
    assert!(host.seen().is_empty());
}

#[tokio::test]
async fn authorized_executes_the_call_with_its_resolved_fields() {
    let fake = Fake::new(Script {
        execute_tool: Ok(fake::text_tool_result("authorized")),
        ..fake::script()
    });
    let host = Progress::default();
    let operations = fake::operations(&fake).with_host_progress_callback(Arc::new(host.clone()));
    let call_progress = Progress::default();
    let start = Utc::now();
    let wire = authorized_wire(start, call_progress.clone());
    let call = AuthorizedCall::from_wire(wire).unwrap();
    let result = operations
        .execute(
            GatewayOperation::Authorized(Box::new(call)),
            &authenticated_context("srv-1", WireCompat::Modern),
        )
        .await
        .unwrap();
    assert_eq!(tool_text(&result), ("authorized".to_owned(), false));
    assert_executed(&fake, &start, &call_progress, &host);
}

#[tokio::test]
async fn authorized_passes_a_backend_failure_on_instead_of_formatting_it() {
    let script = Script {
        execute_tool: Err(GatewayError::Http {
            status: 400,
            detail: JsonValue::String("bad request".to_owned()),
        }),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let wire = AuthorizedToolCall::<Progress> {
        name: "echo".to_owned(),
        arguments: Object::new(),
        allowed_mcp_servers: Vec::new(),
        start_time: Utc::now(),
        host_progress_callback: None,
        guardrail_context: None,
        logging_data: Object::new(),
    };
    let call = AuthorizedCall::from_wire(wire).unwrap();
    let error = operations
        .execute(
            GatewayOperation::Authorized(Box::new(call)),
            &fake::context(),
        )
        .await
        .unwrap_err();
    let GatewayError::Http { status, detail } = error else {
        panic!("expected an HTTP error")
    };
    assert_eq!(status, 400);
    assert_eq!(detail, JsonValue::String("bad request".to_owned()));
}

#[rstest]
#[case::absent("{}", None)]
#[case::null(r#"{"requested_server_id":null}"#, None)]
#[case::bool(r#"{"requested_server_id":true}"#, None)]
#[case::number(r#"{"requested_server_id":2}"#, None)]
#[case::empty_text(r#"{"requested_server_id":""}"#, None)]
#[case::array(r#"{"requested_server_id":[]}"#, None)]
#[case::object(r#"{"requested_server_id":{}}"#, None)]
#[case::text(r#"{"requested_server_id":"srv-1"}"#, Some("srv-1"))]
#[tokio::test]
async fn authorized_reads_the_requested_server_id_only_from_non_empty_text(
    #[case] logging: &str,
    #[case] expected: Option<&str>,
) {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let logging_data: Object = serde_json::from_str(logging).unwrap();
    let wire = AuthorizedToolCall::<Progress> {
        name: "echo".to_owned(),
        arguments: Object::new(),
        allowed_mcp_servers: Vec::new(),
        start_time: Utc::now(),
        host_progress_callback: None,
        guardrail_context: None,
        logging_data,
    };
    let call = AuthorizedCall::from_wire(wire).unwrap();
    operations
        .execute(
            GatewayOperation::Authorized(Box::new(call)),
            &fake::context(),
        )
        .await
        .unwrap();
    let calls = fake.calls();
    let Call::ExecuteTool {
        requested_server_id,
        ..
    } = &calls[0]
    else {
        panic!("expected the backend execution")
    };
    assert_eq!(requested_server_id.as_deref(), expected);
}
