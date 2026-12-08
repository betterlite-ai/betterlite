use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::faults::list_outcomes::{
    AggregateToolListing, ListFaultCategory, ServerListFault, ServerListOk, ServerOutcome,
};
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;
use secrecy::SecretString;

use super::fake::{self, Call, Credential, Fake, Forwarded, Script};
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::GatewayOperation;
use crate::mcp::ops_gateway::results::GatewayResult;
use crate::mcp::tool_search::virtual_tools::{
    MCP_PROXY_TOOL_DEFINITIONS, VIRTUAL_TOOL_DEFINITIONS,
};
use crate::mcp::upstream_auth::Headers;

fn listing_with_outcomes() -> Script {
    Script {
        list_tools: Ok(AggregateToolListing {
            tools: vec![fake::tool("srv-echo", "Echo tool")],
            outcomes: vec![
                (
                    "srv".to_owned(),
                    ServerOutcome::Ok(ServerListOk { tool_count: 1 }),
                ),
                (
                    "other".to_owned(),
                    ServerOutcome::Fault(ServerListFault {
                        tag: ListFaultCategory::Forbidden,
                        status_code: Some(403),
                    }),
                ),
            ],
        }),
        ..fake::script()
    }
}

#[tokio::test]
async fn list_tools_converts_tools_and_reports_server_outcomes_in_meta() {
    let fake = Fake::new(listing_with_outcomes());
    let operations = fake::operations(&fake);
    let result = operations
        .execute(GatewayOperation::ListTools, &fake::context())
        .await
        .unwrap();
    let GatewayResult::ListTools(listing) = result else {
        panic!("expected a tool listing")
    };
    assert_eq!(listing.tools.len(), 1);
    assert_eq!(listing.tools[0].name, "srv-echo");
    assert_eq!(listing.tools[0].description.as_deref(), Some("Echo tool"));
    assert_eq!(listing.next_cursor, None);
    let expected: Object = serde_json::from_str(
        r#"{"litellm.ai/server_outcomes":{"srv":{"status":"ok","tool_count":1},"other":{"status":"forbidden","http_status":403}}}"#,
    )
    .unwrap();
    assert_eq!(listing.meta, Some(expected));
    assert_eq!(
        fake.calls(),
        vec![Call::ListTools {
            log_to_spendlogs: true,
            names: None,
            client_ip: None,
            proxy_mode: false,
            forwarded: Forwarded::default(),
        }]
    );
}

#[tokio::test]
async fn list_tools_reports_no_meta_without_server_outcomes() {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let result = operations
        .execute(GatewayOperation::ListTools, &fake::context())
        .await
        .unwrap();
    let GatewayResult::ListTools(listing) = result else {
        panic!("expected a tool listing")
    };
    assert!(listing.tools.is_empty());
    assert_eq!(listing.meta, None);
}

#[tokio::test]
async fn list_tools_turns_an_http_error_detail_into_an_invalid_request() {
    let detail: JsonValue = serde_json::from_str(r#"{"error":"not allowed"}"#).unwrap();
    let script = Script {
        list_tools: Err(GatewayError::Http {
            status: 403,
            detail,
        }),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let error = operations
        .execute(GatewayOperation::ListTools, &fake::context())
        .await
        .unwrap_err();
    let GatewayError::Mcp { code, message } = error else {
        panic!("expected an MCP protocol error")
    };
    assert_eq!(code, -32600);
    assert_eq!(message, "not allowed");
}

#[tokio::test]
async fn list_tools_answers_an_empty_listing_for_a_non_http_failure() {
    let script = Script {
        list_tools: Err(GatewayError::Other {
            error_type: "MCPError".to_owned(),
            message: "upstream down".to_owned(),
        }),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(GatewayOperation::ListTools, &fake::context())
        .await
        .unwrap();
    let GatewayResult::ListTools(listing) = result else {
        panic!("expected a tool listing")
    };
    assert!(listing.tools.is_empty());
    assert_eq!(listing.next_cursor, None);
    assert_eq!(listing.meta, None);
}

#[tokio::test]
async fn list_tools_in_proxy_mode_lists_the_proxy_definitions_without_the_backend() {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.mcp_proxy_mode = true;
    let result = operations
        .execute(GatewayOperation::ListTools, &context)
        .await
        .unwrap();
    let GatewayResult::ListTools(listing) = result else {
        panic!("expected a tool listing")
    };
    let names: Vec<&str> = listing
        .tools
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    let expected: Vec<&str> = MCP_PROXY_TOOL_DEFINITIONS
        .iter()
        .map(|definition| definition.name)
        .collect();
    assert_eq!(names, expected);
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn list_tools_with_tool_search_enabled_lists_the_virtual_definitions() {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.user_api_key_auth = Some(fake::auth(
        r#"{"token":"key","object_permission":{"object_permission_id":"perm","mcp_tool_search_enabled":true}}"#,
    ));
    let result = operations
        .execute(GatewayOperation::ListTools, &context)
        .await
        .unwrap();
    let GatewayResult::ListTools(listing) = result else {
        panic!("expected a tool listing")
    };
    let names: Vec<&str> = listing
        .tools
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    let expected: Vec<&str> = VIRTUAL_TOOL_DEFINITIONS
        .iter()
        .map(|definition| definition.name)
        .collect();
    assert_eq!(names, expected);
    assert!(fake.calls().is_empty());
}

#[rstest]
#[case::flag_false(r#"{"token":"key","object_permission":{"object_permission_id":"perm","mcp_tool_search_enabled":false}}"#)]
#[case::flag_absent(r#"{"token":"key","object_permission":{"object_permission_id":"perm"}}"#)]
#[tokio::test]
async fn list_tools_needs_the_tool_search_flag_true_on_the_key(#[case] fields: &str) {
    let fake = Fake::new(fake::script());
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.user_api_key_auth = Some(fake::auth(fields));
    context.mcp_servers = Some(vec!["srv".to_owned()]);
    context.client_ip = Some("10.0.0.7".to_owned());
    let result = operations
        .execute(GatewayOperation::ListTools, &context)
        .await
        .unwrap();
    let GatewayResult::ListTools(listing) = result else {
        panic!("expected a tool listing")
    };
    assert!(listing.tools.is_empty());
    assert_eq!(
        fake.calls(),
        vec![Call::ListTools {
            log_to_spendlogs: true,
            names: Some(vec!["srv".to_owned()]),
            client_ip: Some("10.0.0.7".to_owned()),
            proxy_mode: false,
            forwarded: Forwarded {
                credentials: vec![Credential::Auth],
                client_ip: Some("10.0.0.7".to_owned()),
                ..Forwarded::default()
            },
        }]
    );
}

#[tokio::test]
async fn list_tools_in_proxy_mode_wins_over_a_tool_search_enabled_key() {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.mcp_proxy_mode = true;
    context.user_api_key_auth = Some(fake::auth(
        r#"{"token":"key","object_permission":{"object_permission_id":"perm","mcp_tool_search_enabled":true}}"#,
    ));
    let result = operations
        .execute(GatewayOperation::ListTools, &context)
        .await
        .unwrap();
    let GatewayResult::ListTools(listing) = result else {
        panic!("expected a tool listing")
    };
    let names: Vec<&str> = listing
        .tools
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    let expected: Vec<&str> = MCP_PROXY_TOOL_DEFINITIONS
        .iter()
        .map(|definition| definition.name)
        .collect();
    assert_eq!(names, expected);
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn list_tools_forwards_the_request_credentials_to_the_backend() {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.user_api_key_auth = Some(fake::auth(r#"{"token":"key"}"#));
    context.mcp_auth_header = Some(SecretString::from("token"));
    context.mcp_server_auth_headers = Some(ServerAuthHeaders::from([(
        "srv".to_owned(),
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
    operations
        .execute(GatewayOperation::ListTools, &context)
        .await
        .unwrap();
    let calls = fake.calls();
    let Call::ListTools { forwarded, .. } = &calls[0] else {
        panic!("expected the backend listing")
    };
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
