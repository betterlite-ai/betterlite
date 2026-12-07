#![cfg(test)]

#[expect(
    dead_code,
    reason = "the shared chat-loop fixtures carry more than these two responses tests read"
)]
#[expect(
    clippy::duplicate_mod,
    reason = "the chat-loop fixtures are loaded as this module's own support too: mcp_loop::tests::support is private to a sibling, so it can't be imported here"
)]
#[path = "../tests/support.rs"]
mod support;

use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::responses_mcp_discovery::{McpToolListing as _, ToolListingRequest};
use betterlite_core::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use betterlite_core::api::responses_mcp_execute::records::CallContext;
use betterlite_core::api::responses_mcp_stream_loop::records::ToolExecutor as _;
use betterlite_core::api::responses_mcp_tool_selection::McpToolCall;
use betterlite_core::api::responses_parameters::mcp_headers::McpHeaders;
use betterlite_models::decisions::Json;

use self::support::{RawMcpServer, fixed_clock, settings, transports};

use super::{ResponsesMcpPorts, ResponsesPortsError};

fn ports(url: &str) -> ResponsesMcpPorts {
    let servers = BTreeMap::from([(String::from("fake"), settings(url, Some("configured")))]);
    ResponsesMcpPorts::new(servers, &transports(), fixed_clock).expect("the ports build")
}

fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("the caller builds")
}

fn listing<'request>(
    auth: &'request UserAPIKeyAuth,
    servers: Option<&'request [String]>,
) -> ToolListingRequest<'request, UserAPIKeyAuth> {
    ToolListingRequest {
        auth: Some(auth),
        permissions: None,
        servers,
        mcp_auth_header: None,
        mcp_server_auth_headers: None,
        raw_headers: None,
        litellm_trace_id: None,
        request_tags: &[],
        log_list_tools_to_spendlogs: false,
        list_tools_log_source: "responses-test",
    }
}

#[test]
fn listing_with_proxy_auth() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let ports = ports(&server.url());
        let auth = caller();
        let tools = ports.list_tools(&listing(&auth, None)).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "fake-search");
        assert_eq!(tools[0].description.as_deref(), Some("finds things"));
        let scoped = [String::from("missing")];
        let failure = ports
            .list_tools(&listing(&auth, Some(&scoped)))
            .await
            .unwrap_err();
        assert!(matches!(failure, ResponsesPortsError::Service(_)));
    });
}

fn search_call() -> McpToolCall {
    McpToolCall::Fields(BTreeMap::from([
        (String::from("name"), Json::Text(String::from("search"))),
        (
            String::from("arguments"),
            Json::Text(String::from(r#"{"q": "x"}"#)),
        ),
        (String::from("call_id"), Json::Text(String::from("call_1"))),
    ]))
}

#[test]
fn executor_runs_tool_call() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let execute = ports(&server.url()).executor();
        let tool_server_map = BTreeMap::from([(String::from("search"), String::from("fake"))]);
        let calls = [search_call()];
        let headers = McpHeaders {
            auth_header: None,
            server_auth_headers: None,
            oauth2_headers: None,
            raw_headers: None,
        };
        let context = CallContext {
            auth: None,
            principal: PrincipalFacts::default(),
            call_id: Some(String::from("call-1")),
            trace_id: None,
            tags: Vec::new(),
            guardrail_context: BTreeMap::new(),
            proxy_logging: false,
            key_header_name: None,
            upstream_header_names: Vec::new(),
        };
        let results = execute
            .execute_tools(&ResponsesMcpExecuteInput {
                tool_server_map: &tool_server_map,
                tool_calls: &calls,
                headers: &headers,
                context: &context,
            })
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].result, "called search");
        assert_eq!(results[0].tool_call_id.as_deref(), Some("call_1"));
        let called: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|recorded| recorded.method.as_deref() == Some("tools/call"))
            .collect();
        assert_eq!(called.len(), 1);
        assert_eq!(called[0].tool.as_deref(), Some("search"));
        let arguments: Json = serde_json::from_str(r#"{"q": "x"}"#).unwrap();
        assert_eq!(called[0].arguments, arguments);
    });
}
