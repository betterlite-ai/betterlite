#![cfg(test)]

use std::{collections::BTreeMap, ptr::addr_eq};

use betterlite_mcp::wire_compat::{errors::UpstreamAuthError, tool_outcome::WireCompat};
use betterlite_server_mcp::mcp::{
    hook_payloads::GuardrailContext,
    ops_execution::{logging::LogError, types::RequestData},
};
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};

use super::{super::call::direct, ExecutionError, RestAccessError, ToolCallFailure};
use crate::{
    api::mcp_rest_tool_execution::ports::ExecuteToolCall,
    app::inference::pre_call::pre_call_step,
    management_effects::wrapper::default_management_auth,
    pre_call::{route_type::RouteType, step_port::PreCallInput},
};

#[test]
fn direct_credentials() {
    let now = Utc::now().fixed_offset();
    let token = SecretString::from("mcp-only");
    let headers = BTreeMap::new();
    let oauth = BTreeMap::new();
    let data = RequestData::new();
    let guardrail = GuardrailContext::default();
    let call = direct(
        &ExecuteToolCall {
            root: Some("/tenant"),
            log: &super::Details::from(&data),
            name: "echo",
            arguments: &data,
            allowed_servers: &[],
            requested_server_id: "first",
            auth: None,
            mcp_auth_header: Some(&token),
            server_auth_headers: &headers,
            oauth2_headers: Some(&oauth),
            raw_headers: &[],
            client_ip: Some("10.0.0.1"),
            guardrail_context: &guardrail,
            request_data: &data,
            start_time: now,
        },
        "/gateway",
    );
    assert_eq!(call.root_path, "/tenant");
    assert_eq!(call.scalar_root_path, "/gateway");
    assert_eq!(call.name, "echo");
    assert_eq!(call.requested_server_id, Some("first"));
    assert_eq!(call.mcp_auth_header.unwrap().expose_secret(), "mcp-only");
    let server_auth = call.server_auth_headers.unwrap();
    assert!(addr_eq(server_auth, &raw const headers));
    assert!(addr_eq(call.oauth2_headers.unwrap(), &raw const oauth));
    assert!(addr_eq(call.request_data, &raw const data));
    let context = call.guardrail_context.unwrap();
    assert!(addr_eq(context, &raw const guardrail));
    assert_eq!(call.client_ip, Some("10.0.0.1"));
    assert_eq!(call.start_time, now);
    assert_eq!(call.wire_compat, WireCompat::Legacy);
}

#[test]
fn keeps_upstream_auth_and_status() {
    let error = ExecutionError::<RestAccessError>::UpstreamAuth(UpstreamAuthError {
        status_code: 401,
        server_name: "toolsrv".to_owned(),
        www_authenticate: Some("Bearer".to_owned()),
    });
    assert!(
        matches!(ToolCallFailure::from(&error),ToolCallFailure::UpstreamAuth(challenge) if challenge.www_authenticate.as_deref()==Some("Bearer"))
    );
    let denial = ExecutionError::<RestAccessError>::mismatch("toolsrv", "other", "echo");
    let expected = denial.http_response().unwrap();
    assert!(
        matches!(ToolCallFailure::from(&denial),ToolCallFailure::Http {status,detail,..} if status==expected.status && detail==expected.detail)
    );
    let cancelled = ExecutionError::<RestAccessError>::Cancelled;
    let cause = ToolCallFailure::from(&cancelled).call_failure();
    assert_eq!(
        cause.error_type,
        ToolCallFailure::from_log(LogError::Cancelled)
            .call_failure()
            .error_type
    );
}

#[test]
fn stamps_execution_details() {
    use betterlite_models::decisions::Json;

    use super::{Details, RequestData, StandardLoggingMcpToolCall, ToolCallLog as _};
    let data: RequestData = serde_json::from_str(r#"{"trace":"abc","raw_headers":{"Authorization":"Bearer secret"},"mcp_auth_header":"MCP secret","mcp_server_auth_headers":{"srv":"secret"},"oauth2_headers":{"Authorization":"oauth"},"user_api_key_auth":{"token":"secret"}}"#).unwrap();
    let meta = StandardLoggingMcpToolCall::without_server("serialize", &RequestData::new(), None);
    let details = Details::from(&data);
    assert!(details.request_logger().is_none());
    details.set_tool_metadata(&meta, "MCP: serialize");
    let values = details.call_details().unwrap();
    assert_eq!(values.len(), 3);
    assert_eq!(
        values.get("model"),
        Some(&Json::Text("MCP: serialize".to_owned()))
    );
    assert_eq!(values.get("trace"), Some(&Json::Text("abc".to_owned())));
    assert!(
        matches!(values.get("mcp_tool_call_metadata"),Some(Json::Object(fields)) if fields.get("name")==Some(&Json::Text("serialize".to_owned())))
    );
}

#[tokio::test]
async fn post_call_omits_intake_secrets() {
    use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
    use http::{Request, header::AUTHORIZATION};

    use super::{Details, ToolCallLog as _};

    let ports = super::super::tests::ports();
    let (http_parts, ()) = Request::post("/mcp-rest/tools/call")
        .header(AUTHORIZATION, "Bearer fixture-key")
        .body(())
        .unwrap()
        .into_parts();
    let key = default_management_auth(None).unwrap();
    let output = pre_call_step(&ports.state)
        .pre_call(PreCallInput {
            data: serde_json::from_str(r#"{"model":"MCP: echo","name":"echo"}"#).unwrap(),
            request: &http_parts,
            key: &key,
            route_type: RouteType::CallMcpTool,
            version: None,
            model: None,
            skip_guardrails: true,
        })
        .await
        .unwrap();
    assert_eq!(
        output.data["secret_fields"]["raw_headers"]["authorization"],
        "Bearer fixture-key"
    );
    let request: RequestData = convert(&output.data).unwrap();
    let details = Details::from(&request);
    let contents = details.call_details().unwrap();
    assert!(!contents.contains_key("secret_fields"));
    assert!(
        !serde_json::to_string(contents)
            .unwrap()
            .contains("fixture-key")
    );
    assert_eq!(contents.get("name"), request.get("name"));
}

#[tokio::test]
async fn routing_reads_live_owners() {
    use super::super::tests::{ports as live_ports, registry_with, tool_server};
    use super::{LiveRoute, Routing as _};
    let ports = live_ports();
    let server = tool_server();
    let route = LiveRoute {
        ports: &ports,
        servers: registry_with(server.clone(), Vec::new()),
    };
    let registry = &ports.mcp.core.registry;
    assert!(addr_eq(route.policy(), &raw const registry.prefixes));
    assert_eq!(route.registry_servers(), [&server]);
    assert!(
        route
            .prefixes_of(&server)
            .iter()
            .any(|prefix| prefix == "toolsrv")
    );
    let name = "toolsrv-serialize";
    assert_eq!(route.server_owning_prefix(name).as_ref(), Some(&server));
    assert!(route.server_owning_prefix("unknown-serialize").is_none());
    assert!(route.server_for_tool_name(name).is_none());
    assert!(!route.exposes_tool(&server, "serialize"));
    registry
        .owners
        .write()
        .unwrap()
        .mapping
        .insert("serialize".to_owned(), "toolsrv".to_owned());
    assert!(route.exposes_tool(&server, "serialize"));
    assert_eq!(route.server_for_tool_name(name).as_ref(), Some(&server));
}

#[test]
fn serialization_keeps_source() {
    use super::{Arc, InternalError};
    let json = Arc::new(serde_json::from_str::<String>("{").unwrap_err());
    let cause = ExecutionError::<RestAccessError>::Internal {
        error_type: "SerializationError".to_owned(),
        source: InternalError::Serialization(Arc::clone(&json)),
    };
    let ToolCallFailure::Serialization(source) = ToolCallFailure::from(&cause) else {
        panic!("serialization cause lost")
    };
    assert!(Arc::ptr_eq(&source, &json));
}
