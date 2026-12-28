#![cfg(test)]

use super::{CallerContext, GuardrailCallContext, GuardrailHook as _, JsonValue, Ports, kwargs};
use crate::app::{callbacks::start, mcp::state::McpState, tests::started_state};
use crate::routes::tests::{empty_config, state_for};
use betterlite_config::loader::ConfigLoader;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_server_mcp::mcp::{
    catalog_guard::guard::GuardrailCallType,
    ops_execution::{guardrails::PostCallGuardrails as _, types::RequestData},
};
use std::collections::BTreeMap;

#[tokio::test]
async fn catalog_payload() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let services = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    let caller = CallerContext {
        user_id: Some("owner".to_owned()),
        team_id: Some("team".to_owned()),
        end_user_id: Some("end".to_owned()),
        api_key_hash: Some("hashed".to_owned()),
    };
    let schema = BTreeMap::from([("type".to_owned(), JsonValue::String("object".to_owned()))]);
    let headers = BTreeMap::from([("x-client".to_owned(), "mcp".to_owned())]);
    let context = GuardrailCallContext {
        call_type: GuardrailCallType::ListMcpTools,
        guardrails_only: true,
        tool_name: "serialize",
        server_name: "toolsrv",
        rate_limit_server_name: "alias",
        caller: Some(&caller),
        headers: &headers,
        description: "Return JSON",
        input_schema: &schema,
    };
    let request = kwargs(&context, caller.clone()).unwrap();
    assert_eq!(request.name, "serialize");
    assert_eq!(request.server_name.as_deref(), Some("toolsrv"));
    assert_eq!(request.mcp_rate_limit_server_name.as_deref(), Some("alias"));
    assert_eq!(request.user_api_key_user_id, caller.user_id);
    assert_eq!(request.user_api_key_team_id, caller.team_id);
    assert_eq!(request.user_api_key_end_user_id, caller.end_user_id);
    assert_eq!(request.user_api_key_hash, caller.api_key_hash);
    assert_eq!(request.headers, headers);
    assert_eq!(request.mcp_tool_description.as_deref(), Some("Return JSON"));
    assert!(request.mcp_input_schema.unwrap().contains_key("type"));
    let data = services.pre_call_hook(context).await.unwrap().unwrap();
    assert_eq!(
        data.get("mcp_tool_name"),
        Some(&JsonValue::String("serialize".to_owned()))
    );
    assert_eq!(
        data.get("mcp_input_schema"),
        Some(&JsonValue::Object(schema))
    );
}

#[tokio::test]
async fn unguarded_result_is_unchanged() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    let result: CallToolResult = serde_json::from_str(
        r#"{
        "content":[{"type":"text","text":"ok"}],
        "structuredContent":{"count":3},"isError":true,"_meta":{"source":"local"}
    }"#,
    )
    .unwrap();
    let actual = (&ports)
        .post_mcp_call(result.clone(), &RequestData::new(), None)
        .await
        .unwrap();
    assert_eq!(actual, result);
}

#[tokio::test]
async fn post_call_uses_live_filter() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "guardrails:
  - guardrail_name: filter
    litellm_params:
      guardrail: litellm_content_filter
      mode: post_mcp_call
      default_on: true
      blocked_words: [{keyword: forbidden, action: BLOCK}]",
    )
    .unwrap();
    let state = started_state(&config).await;
    start_from_config(
        &state.shared.guardrails.runtime,
        &config.sections.guardrail_params,
    )
    .await
    .unwrap();
    start(&state).await.unwrap();
    let mcp = McpState::shared(&state);
    let services = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    let request: RequestData =
        serde_json::from_str(r#"{"model":"mcp-tool-call","guardrails":["filter"]}"#).unwrap();
    let allowed: CallToolResult =
        serde_json::from_str(r#"{"content":[{"type":"text","text":"safe"}],"isError":false}"#)
            .unwrap();
    assert_eq!(
        (&services)
            .post_mcp_call(allowed.clone(), &request, None)
            .await
            .unwrap(),
        allowed
    );
    let blocked =
        serde_json::from_str(r#"{"content":[{"type":"text","text":"forbidden"}],"isError":false}"#)
            .unwrap();
    let failure = (&services)
        .post_mcp_call(blocked, &request, None)
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("forbidden"), "{failure}");
}
