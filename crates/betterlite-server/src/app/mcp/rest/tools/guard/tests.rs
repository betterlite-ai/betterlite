#![cfg(test)]

use std::{collections::BTreeMap, sync::Arc};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_server_mcp::mcp::{
    catalog_guard::guard::GuardrailCallType,
    hook_payloads::{McpHookKwargs, ToolArguments},
    ops_execution::{guardrails::PostCallGuardrails as _, types::RequestData},
};

use super::{
    super::tests::{configured, filtered_ports, ports_for, registry_with},
    Guard, GuardrailCallContext, GuardrailHook as _, JsonValue, Post, ScanSettings, catalog_log,
    kwargs,
};
use crate::{
    proxy_logging::{state::callbacks::install_hooks_service, testing::RecordingProxyHooks},
    routes::tests::{empty_config, state_for},
};

#[tokio::test]
async fn catalog_payload() {
    let state = state_for(&empty_config());
    let services = ports_for(&state);
    let record = serde_json::from_str(r#"{"api_key":"hashed","user_id":"owner","team_id":"team","end_user_id":"end","metadata":{"guardrails":["account"]},"team_metadata":{"guardrails":["team-policy"]},"project_metadata":{"guardrails":["project-policy"]}}"#).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(record)).unwrap();
    let hook = Guard(Arc::clone(&services.hooks), Some(&key));
    let ordinary = Arc::new(RecordingProxyHooks::default());
    let service = Arc::clone(&ordinary);
    install_hooks_service(&state.shared.proxy_logging, service);
    let schema = BTreeMap::from([("type".to_owned(), JsonValue::String("object".to_owned()))]);
    let headers = BTreeMap::from([("x-client".to_owned(), "mcp".to_owned())]);
    let context = GuardrailCallContext {
        call_type: GuardrailCallType::ListMcpTools,
        guardrails_only: true,
        tool_name: "serialize",
        server_name: "toolsrv",
        rate_limit_server_name: "alias",
        caller: None,
        headers: &headers,
        description: "Return JSON",
        input_schema: &schema,
    };
    check_catalog_request(&kwargs(&context, Some(&key)).unwrap(), &headers);
    let data = hook.pre_call_hook(context).await.unwrap().unwrap();
    assert!(ordinary.pre_call_data().is_empty());
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        panic!("missing catalog metadata")
    };
    let encoded = serde_json::to_string(metadata.get("guardrails").unwrap()).unwrap();
    assert!(encoded.contains("account"));
    assert!(encoded.contains("team-policy"));
    assert!(encoded.contains("project-policy"));
    assert_eq!(
        data.get("mcp_tool_name"),
        Some(&JsonValue::String("serialize".to_owned()))
    );
    assert_eq!(
        data.get("mcp_input_schema"),
        Some(&JsonValue::Object(schema))
    );
}

fn check_catalog_request(request: &McpHookKwargs, headers: &BTreeMap<String, String>) {
    assert_eq!(request.name, "serialize");
    assert_eq!(request.server_name.as_deref(), Some("toolsrv"));
    assert_eq!(request.mcp_rate_limit_server_name.as_deref(), Some("alias"));
    assert_eq!(request.user_api_key_user_id.as_deref(), Some("owner"));
    assert_eq!(request.user_api_key_team_id.as_deref(), Some("team"));
    assert_eq!(request.user_api_key_end_user_id.as_deref(), Some("end"));
    assert_eq!(request.user_api_key_hash.as_deref(), Some("hashed"));
    assert_eq!(&request.headers, headers);
    assert_eq!(request.mcp_tool_description.as_deref(), Some("Return JSON"));
    assert!(
        request
            .mcp_input_schema
            .as_ref()
            .unwrap()
            .contains_key("type")
    );
}

#[tokio::test]
async fn unguarded_result_is_unchanged() {
    let state = state_for(&empty_config());
    let ports = ports_for(&state);
    let result: CallToolResult = serde_json::from_str(
        r#"{
        "content":[{"type":"text","text":"ok"}],
        "structuredContent":{"count":3},"isError":true,"_meta":{"source":"local"}
    }"#,
    )
    .unwrap();
    let actual = Post(&ports, None)
        .post_mcp_call(result.clone(), &RequestData::new(), None)
        .await
        .unwrap();
    assert_eq!(actual, result);
}

#[tokio::test]
async fn post_call_uses_live_filter() {
    use crate::api::mcp_rest_tool_execution::ports::ToolCallLogs as _;
    use crate::app::inference::attempt_metadata::tests::logging;
    let services = filtered_ports("post_mcp_call", false).await;
    let state = Arc::into_inner(logging(0.0).state)
        .unwrap()
        .into_inner()
        .unwrap();
    let log = services.call_log(state, &RequestData::new());
    let logger = log.logging().request_logger().unwrap();
    let post = Post(&services, Some(logger.as_ref()));
    let request: RequestData =
        serde_json::from_str(r#"{"model":"mcp-tool-call","guardrails":["filter"],"litellm_logging_obj":{"call_type":"ocr"}}"#).unwrap();
    let allowed: CallToolResult =
        serde_json::from_str(r#"{"content":[{"type":"text","text":"safe"}],"isError":false}"#)
            .unwrap();
    assert_eq!(
        post.post_mcp_call(allowed.clone(), &request, None)
            .await
            .unwrap(),
        allowed
    );
    let snapshot = logger.data().unwrap();
    let records = &snapshot["litellm_params"]["metadata"]["standard_logging_guardrail_information"];
    assert_eq!(records.as_array().unwrap().len(), 1);
    assert_eq!(records[0]["guardrail_name"], "filter");
    let blocked =
        serde_json::from_str(r#"{"content":[{"type":"text","text":"forbidden"}],"isError":false}"#)
            .unwrap();
    let failure = post
        .post_mcp_call(blocked, &request, None)
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("forbidden"), "{failure}");
    let failed = logger.data().unwrap();
    let evaluations =
        &failed["litellm_params"]["metadata"]["standard_logging_guardrail_information"];
    assert_eq!(evaluations.as_array().unwrap().len(), 2);
    assert_eq!(evaluations[1]["guardrail_status"], "guardrail_intervened");
}

use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::{
    catalog_guard::headers::{HeaderSanitizeContext, logging_safe_mcp_headers},
    tool_precheck::kwargs::{PreCallHookInputs, pre_call_kwargs},
};
const IDENTITY_HEADERS: &str = "general_settings:
  user_header_name: X-User
  user_header_mappings: [{header_name: X-End, litellm_user_role: customer}]";

#[tokio::test]
async fn registry_updates_protect_catalog_and_execution() {
    let state = configured(IDENTITY_HEADERS);
    let ports = ports_for(&state);
    let raw = BTreeMap::from([
        ("x-vendor-token".to_owned(), "private".to_owned()),
        ("x-end".to_owned(), "end".to_owned()),
        ("x-user".to_owned(), "owner".to_owned()),
    ]);
    let old = ports.scan().await;
    assert_eq!(
        logging_safe_mcp_headers(&raw, &HeaderSanitizeContext::from(&old)),
        raw
    );
    let target: MCPServer =
        serde_json::from_str(r#"{"server_id":"target","name":"target","transport":"http"}"#)
            .unwrap();
    let other: MCPServer = serde_json::from_str(r#"{"server_id":"other","name":"other","transport":"http","extra_headers":["X-Vendor-Token","X-End","X-User"]}"#).unwrap();
    *ports.mcp.core.registry.servers.write().await = registry_with(target.clone(), vec![other]);
    let scan = ports.scan().await;
    let guard = Guard(Arc::clone(&ports.hooks), None);
    let logging = catalog_log(&ports, &guard, &raw, &scan);
    let expected = BTreeMap::from([
        ("x-end".to_owned(), "end".to_owned()),
        ("x-user".to_owned(), "owner".to_owned()),
    ]);
    assert_eq!(
        logging_safe_mcp_headers(
            logging.headers,
            &HeaderSanitizeContext {
                identity_header_names: logging.identity_headers,
                upstream_credential_names: logging.credential_headers,
                custom_key_header_name: logging.custom_key_header,
                client_side_auth_header_name: logging.client_auth_header,
            }
        ),
        expected
    );
    check_execution_headers(&target, &raw, &scan, &expected);
}

fn check_execution_headers(
    target: &MCPServer,
    raw: &BTreeMap<String, String>,
    scan: &ScanSettings,
    expected: &BTreeMap<String, String>,
) {
    let request = pre_call_kwargs(&PreCallHookInputs {
        name: "echo",
        arguments: &ToolArguments::new(),
        server_name: "target",
        auth: None,
        server: target,
        raw_headers: raw,
        header_context: &HeaderSanitizeContext::from(scan),
        guardrail_context: None,
    })
    .unwrap();
    assert_eq!(&request.headers, expected);
}

#[tokio::test]
async fn execution_hooks_use_the_proxy() {
    use super::{CallHooks, Object, ProxyLoggingHooks};
    use crate::proxy_logging::testing;
    use betterlite_core::routes::CallType;
    use betterlite_server_mcp::mcp::tool_precheck::hooks::McpGuardrailHooks as _;
    let harness = testing::proxy_logging().unwrap();
    let services = ports_for(&state_for(&empty_config()));
    let hooks = CallHooks {
        proxy: Arc::new(ProxyLoggingHooks {
            policies: Arc::clone(&services.hooks.policies),
            logging: Arc::clone(&harness.logging),
            premium_user: true,
        }),
        logger: None,
    };
    assert!(hooks.auth_guardrails().settings.premium_user);
    let mut data = Object::new();
    hooks.pre_call(None, &mut data).await.unwrap();
    hooks.during_call(None, &mut data).await.unwrap();
    let recorded = harness.hooks.calls();
    assert_eq!(recorded.pre_calls, 1);
    assert_eq!(recorded.during, vec![CallType::CallMcpTool]);
}
