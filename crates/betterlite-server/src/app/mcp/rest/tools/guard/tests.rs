#![cfg(test)]

use super::{Guard, GuardrailCallContext, GuardrailHook as _, JsonValue, Ports, kwargs};
use crate::app::{callbacks::start, mcp::state::McpState, tests::started_state};
use crate::proxy_logging::{state::callbacks::install_hooks_service, testing::RecordingProxyHooks};
use crate::routes::tests::{empty_config, state_for};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_server_mcp::mcp::{
    catalog_guard::guard::GuardrailCallType,
    ops_execution::{guardrails::PostCallGuardrails as _, types::RequestData},
};
use std::{collections::BTreeMap, sync::Arc};

#[tokio::test]
async fn catalog_payload() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let services = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    let record = serde_json::from_str(r#"{"api_key":"hashed","user_id":"owner","team_id":"team","end_user_id":"end","metadata":{"guardrails":["account"]},"team_metadata":{"guardrails":["team-policy"]}}"#).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(record)).unwrap();
    let hook = Guard(Arc::clone(&services.hooks), Some(&key));
    let ordinary = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&ordinary),
    );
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
    let request = kwargs(&context, Some(&key)).unwrap();
    assert_eq!(request.name, "serialize");
    assert_eq!(request.server_name.as_deref(), Some("toolsrv"));
    assert_eq!(request.mcp_rate_limit_server_name.as_deref(), Some("alias"));
    assert_eq!(request.user_api_key_user_id.as_deref(), Some("owner"));
    assert_eq!(request.user_api_key_team_id.as_deref(), Some("team"));
    assert_eq!(request.user_api_key_end_user_id.as_deref(), Some("end"));
    assert_eq!(request.user_api_key_hash.as_deref(), Some("hashed"));
    assert_eq!(request.headers, headers);
    assert_eq!(request.mcp_tool_description.as_deref(), Some("Return JSON"));
    assert!(request.mcp_input_schema.unwrap().contains_key("type"));
    let data = hook.pre_call_hook(context).await.unwrap().unwrap();
    assert!(ordinary.pre_call_data().is_empty());
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        panic!("missing catalog metadata")
    };
    let encoded = serde_json::to_string(metadata.get("guardrails").unwrap()).unwrap();
    assert!(encoded.contains("account"));
    assert!(encoded.contains("team-policy"));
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

use betterlite_mcp::{
    registry::servers::{RegistrySettings, ServerRegistry},
    server_record::MCPServer,
};
use betterlite_server_mcp::mcp::{
    catalog_guard::headers::{HeaderSanitizeContext, logging_safe_mcp_headers},
    tool_precheck::kwargs::{PreCallHookInputs, pre_call_kwargs},
};
#[tokio::test]
async fn registry_updates_protect_catalog_and_execution() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "general_settings:
  user_header_name: X-User
  user_header_mappings: [{header_name: X-End, litellm_user_role: customer}]",
    )
    .unwrap();
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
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
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *mcp.core.registry.servers.write().await =
        ServerRegistry::new(settings, vec![target.clone()], vec![other]);
    let scan = ports.scan().await;
    let guard = Guard(Arc::clone(&ports.hooks), None);
    let logging = ports.catalog_log(&guard, &raw, &scan);
    let catalog = HeaderSanitizeContext {
        identity_header_names: logging.identity_headers,
        upstream_credential_names: logging.credential_headers,
        custom_key_header_name: logging.custom_key_header,
        client_side_auth_header_name: logging.client_auth_header,
    };
    let expected = BTreeMap::from([
        ("x-end".to_owned(), "end".to_owned()),
        ("x-user".to_owned(), "owner".to_owned()),
    ]);
    assert_eq!(
        logging_safe_mcp_headers(logging.headers, &catalog),
        expected
    );
    let request = pre_call_kwargs(&PreCallHookInputs {
        name: "echo",
        arguments: &Default::default(),
        server_name: "target",
        auth: None,
        server: &target,
        raw_headers: &raw,
        header_context: &HeaderSanitizeContext::from(&scan),
        guardrail_context: None,
    })
    .unwrap();
    assert_eq!(request.headers, expected);
}
