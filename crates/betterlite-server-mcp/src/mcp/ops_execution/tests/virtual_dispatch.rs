#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::PoisonError;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::JsonValue as StoredJson;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{
    FakeVirtualLogging, FakeVirtualTools, arguments_fixture, auth_fixture, error_result,
    plain_result, virtual_call,
};
use crate::mcp::ops_execution::logging::MCP_CALL_TOOL_ROUTE;
use crate::mcp::ops_execution::virtual_calls::{coerce_top_k, stored_object};
use crate::mcp::ops_execution::virtual_dispatch::{VirtualError, dispatch_virtual_mcp_tool};
use crate::mcp::search_handlers::error::SearchHandlerError;
use crate::mcp::tool_search::{
    AGENT_SEARCH_TOOL_NAME, MCP_PROXY_CALL_TOOL_NAME, MCP_PROXY_SEARCH_TOOL_NAME,
    MCP_TOOL_CALL_TOOL_NAME, MCP_TOOL_SEARCH_TOOL_NAME, SKILL_SEARCH_TOOL_NAME,
};

fn search_auth() -> UserAPIKeyAuth {
    auth_fixture(
        r#"{"user_id":"u2","object_permission":{"object_permission_id":"p1","mcp_servers":["s1"],"mcp_tool_search_enabled":true}}"#,
    )
}

#[tokio::test]
async fn proxy_mode_rejects_real_tools() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    let result = dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call("read", None, Some(&auth), true),
    )
    .await
    .expect("proxy mode answers without a handler");
    assert_eq!(
        result,
        Some(error_result("Tool read is unavailable on /mcp/proxy"))
    );
    assert!(
        tools
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
    assert!(
        logging
            .names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

#[tokio::test]
async fn non_proxy_mode_ignores_real_tools() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let result =
        dispatch_virtual_mcp_tool(&tools, &logging, virtual_call("read", None, None, false))
            .await
            .expect("a real tool is not virtual");
    assert_eq!(result, None);
    assert!(
        tools
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

#[tokio::test]
async fn proxy_tool_dispatches_without_logging_for_search() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    let result = dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(MCP_PROXY_SEARCH_TOOL_NAME, None, Some(&auth), true),
    )
    .await
    .expect("the proxy search runs");
    assert_eq!(result, Some(plain_result("proxied")));
    let record = tools
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .first()
        .cloned()
        .expect("the proxy handler ran");
    assert_eq!(record.kind, "proxy");
    assert_eq!(record.name, MCP_PROXY_SEARCH_TOOL_NAME);
    assert!(!record.has_logging);
    assert!(
        logging
            .names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

#[tokio::test]
async fn proxy_call_tool_builds_logging_and_records_success() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    let result = dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(MCP_PROXY_CALL_TOOL_NAME, None, Some(&auth), true),
    )
    .await
    .expect("the proxy call runs");
    assert_eq!(result, Some(plain_result("proxied")));
    assert_eq!(
        logging
            .names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
        vec![MCP_PROXY_CALL_TOOL_NAME.to_owned()]
    );
    let record = tools
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .first()
        .cloned()
        .expect("the proxy handler ran");
    assert!(record.has_logging);
    assert_eq!(logging.log.success_records(), vec![plain_result("proxied")]);
}

#[tokio::test]
async fn proxy_handler_failure_logs_a_failure_row() {
    let tools = FakeVirtualTools::default();
    tools
        .reply
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .proxy = Some(Err(SearchHandlerError::forbidden("nope")));
    let logging = FakeVirtualLogging::default();
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    let error = dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(MCP_PROXY_CALL_TOOL_NAME, None, Some(&auth), true),
    )
    .await
    .expect_err("the handler failure propagates");
    assert!(matches!(error, VirtualError::Handler(_)));
    let failures = logging.log.failure_records();
    assert_eq!(failures.len(), 1_usize);
    assert_eq!(failures[0].error_type, "HTTPException");
    assert_eq!(failures[0].message, "nope");
    let hooks = logging.log.post_failures();
    assert_eq!(hooks.len(), 1_usize);
    assert_eq!(hooks[0].route, MCP_CALL_TOOL_ROUTE);
    let keys: Vec<&str> = hooks[0].request_data.keys().map(String::as_str).collect();
    assert_eq!(keys, ["name", "arguments"]);
}

#[tokio::test]
async fn proxy_requires_auth() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let error = dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(MCP_PROXY_SEARCH_TOOL_NAME, None, None, true),
    )
    .await
    .expect_err("proxy tools need an authenticated key");
    assert!(matches!(error, VirtualError::MissingAuth));
    assert!(
        tools
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

#[tokio::test]
async fn tool_search_requires_the_key_flag() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let arguments = arguments_fixture(r#"{"query":"slack"}"#);
    let auth = auth_fixture(r#"{"user_id":"u1"}"#);
    let result = dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(
            MCP_TOOL_SEARCH_TOOL_NAME,
            Some(&arguments),
            Some(&auth),
            false,
        ),
    )
    .await
    .expect("the disabled search answers with an error result");
    assert_eq!(
        result,
        Some(error_result(
            "Tool mcp_tool_search requires mcp_tool_search_enabled on the key"
        ))
    );
    assert!(
        tools
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

#[tokio::test]
async fn tool_search_dispatches() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let auth = search_auth();
    let arguments = arguments_fixture(r#"{"query":"slack","top_k":3}"#);
    let result = dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(
            MCP_TOOL_SEARCH_TOOL_NAME,
            Some(&arguments),
            Some(&auth),
            false,
        ),
    )
    .await
    .expect("the enabled search runs");
    assert_eq!(result, Some(plain_result("searched")));
    let record = tools
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .first()
        .cloned()
        .expect("the search handler ran");
    assert_eq!(
        (record.kind, record.query.as_str(), record.top_k),
        ("tool_search", "slack", 3_i64)
    );
}

#[tokio::test]
async fn tool_search_reads_wrong_typed_fields_as_defaults() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let auth = search_auth();
    let arguments = arguments_fixture(r#"{"query":["slack"],"top_k":["3"]}"#);
    dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(
            MCP_TOOL_SEARCH_TOOL_NAME,
            Some(&arguments),
            Some(&auth),
            false,
        ),
    )
    .await
    .expect("the enabled search runs");
    let record = tools
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .first()
        .cloned()
        .expect("the search handler ran");
    assert_eq!((record.query.as_str(), record.top_k), ("", 5_i64));
}

#[tokio::test]
async fn search_defaults_top_k() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let auth = search_auth();
    let arguments = arguments_fixture(r#"{"query":"slack"}"#);
    dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(
            MCP_TOOL_SEARCH_TOOL_NAME,
            Some(&arguments),
            Some(&auth),
            false,
        ),
    )
    .await
    .expect("the enabled search runs");
    let calls = tools.calls.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(calls.first().expect("the search handler ran").top_k, 5_i64);
}

#[tokio::test]
async fn agent_and_skill_search_dispatch() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let auth = search_auth();
    let arguments = arguments_fixture(r#"{"query":"writer"}"#);
    let agent = dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(AGENT_SEARCH_TOOL_NAME, Some(&arguments), Some(&auth), false),
    )
    .await
    .expect("the agent search runs");
    assert_eq!(agent, Some(plain_result("agents")));
    let skill = dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(SKILL_SEARCH_TOOL_NAME, Some(&arguments), Some(&auth), false),
    )
    .await
    .expect("the skill search runs");
    assert_eq!(skill, Some(plain_result("skills")));
    let kinds: Vec<(&str, i64)> = tools
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|record| (record.kind, record.top_k))
        .collect();
    assert_eq!(kinds, [("agent_search", 5_i64), ("skill_search", 5_i64)]);
}

#[tokio::test]
async fn tool_call_dispatches_with_logging() {
    let tools = FakeVirtualTools::default();
    let logging = FakeVirtualLogging::default();
    let auth = search_auth();
    let arguments = arguments_fixture(r#"{"tool_name":"srv-read","arguments":{"x":1}}"#);
    let result = dispatch_virtual_mcp_tool(
        &tools,
        &logging,
        virtual_call(
            MCP_TOOL_CALL_TOOL_NAME,
            Some(&arguments),
            Some(&auth),
            false,
        ),
    )
    .await
    .expect("the virtual tool call runs");
    assert_eq!(result, Some(plain_result("called")));
    assert_eq!(
        logging
            .names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
        vec![MCP_TOOL_CALL_TOOL_NAME.to_owned()]
    );
    let record = tools
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .first()
        .cloned()
        .expect("the tool call handler ran");
    assert_eq!(record.kind, "tool_call");
    assert_eq!(record.name, "srv-read");
    assert!(record.has_logging);
}

#[rstest]
#[case::absent(None, 5_i64)]
#[case::null(Some("null"), 5_i64)]
#[case::true_value(Some("true"), 1_i64)]
#[case::false_value(Some("false"), 0_i64)]
#[case::integer(Some("7"), 7_i64)]
#[case::float(Some("3.9"), 3_i64)]
#[case::negative_float(Some("-2.1"), -2_i64)]
#[case::numeric_string(Some("\"12\""), 12_i64)]
#[case::padded_string(Some("\" 9 \""), 9_i64)]
#[case::junk_string(Some("\"x\""), 5_i64)]
#[case::list(Some("[1]"), 5_i64)]
fn coerce_top_k_matches_python_int(#[case] source: Option<&str>, #[case] expected: i64) {
    let value =
        source.map(|text| serde_json::from_str::<Json>(text).expect("the top_k fixture builds"));
    assert_eq!(coerce_top_k(value.as_ref(), 5_i64), expected);
}

#[test]
fn stored_object_keeps_only_an_object_value() {
    let value = serde_json::from_str::<Json>(r#"{"x":1,"y":"z"}"#).expect("the arguments build");
    let expected: BTreeMap<String, StoredJson> =
        serde_json::from_str(r#"{"x":1,"y":"z"}"#).expect("the stored arguments build");
    assert_eq!(stored_object(Some(&value)), expected);
    assert!(stored_object(Some(&Json::Null)).is_empty());
    assert!(stored_object(None).is_empty());
}
