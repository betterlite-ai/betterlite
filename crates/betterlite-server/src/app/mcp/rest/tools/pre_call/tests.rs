#![cfg(test)]

use super::{PreCall as _, PreCallInput, RestPreCall};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::mcp::rest::tools::{McpState, Ports};
use crate::pre_call::route_type::RouteType;
use crate::routes::tests::state_for;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use http::{
    Request,
    header::{AUTHORIZATION, HOST},
};
use rstest::rstest;
use std::{collections::BTreeMap, sync::Arc};

#[rstest]
#[case::unauthorized_opt_out(
    "general_settings: {user_header_name: X-User, mcp_client_side_auth_header_name: X-Client-Token}",
    "gateway.example",
    "{}",
    None
)]
#[case::host_is_key(
    "general_settings: {user_header_name: X-User, litellm_key_header_name: Host, mcp_client_side_auth_header_name: X-Client-Token}",
    "localhost",
    r#"{"metadata":{"allow_client_message_redaction_opt_out":true}}"#,
    Some("true")
)]
#[case::team_opt_out(
    "general_settings: {user_header_name: X-User, mcp_client_side_auth_header_name: X-Client-Token}",
    "gateway.example",
    r#"{"team_metadata":{"allow_client_message_redaction_opt_out":true}}"#,
    Some("true")
)]
#[tokio::test]
async fn pre_call_filters_live_credentials(
    #[case] config_text: &str,
    #[case] logged_host: &str,
    #[case] auth: &str,
    #[case] opt_out: Option<&str>,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(config_text)
    .unwrap();
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    let step = RestPreCall {
        ports: Arc::new(ports),
        step: pre_call_step(&state),
    };
    let server = serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http","extra_headers":["X-Vendor-Token","X-User"]}"#).unwrap();
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *mcp.core.registry.servers.write().await =
        ServerRegistry::new(settings, vec![server], Vec::new());
    let redaction_header = "litellm-disable-message-redaction";
    let (parts, ()) = Request::post("/mcp-rest/tools/call")
        .header(AUTHORIZATION, "Bearer gateway-key")
        .header(HOST, "gateway.example")
        .header("X-Vendor-Token", "upstream-secret")
        .header("X-Client-Token", "client-secret")
        .header("X-MCP-toolsrv-Authorization", "scoped-secret")
        .header("X-MCP-Servers", "toolsrv")
        .header("X-MCP-Access-Groups", "inventory")
        .header("X-User", "owner")
        .header(redaction_header, "true")
        .body(())
        .unwrap()
        .into_parts();
    let mut filtered = parts.headers.clone();
    step.ports.filter_headers(&mut filtered).await;
    assert!(!filtered.contains_key(AUTHORIZATION));
    assert!(!filtered.contains_key("x-vendor-token"));
    assert!(!filtered.contains_key("x-client-token"));
    assert!(!filtered.contains_key("x-mcp-toolsrv-authorization"));
    assert_eq!(filtered["x-mcp-servers"], "toolsrv");
    assert_eq!(filtered["x-mcp-access-groups"], "inventory");
    let key =
        UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(auth).unwrap())).unwrap();
    let output = step
        .pre_call(PreCallInput {
            data: serde_json::from_str(r#"{"model":"MCP: echo","name":"echo"}"#).unwrap(),
            request: &parts,
            key: &key,
            route_type: RouteType::CallMcpTool,
            version: None,
            model: None,
            skip_guardrails: true,
        })
        .await
        .unwrap();
    assert_eq!(parts.headers["x-vendor-token"], "upstream-secret");
    assert_eq!(parts.headers[AUTHORIZATION], "Bearer gateway-key");
    let data = JsonValue::Object(output.data);
    assert_eq!(
        data["proxy_server_request"]["url"],
        format!("http://{logged_host}/mcp-rest/tools/call")
    );
    let proxy = data.pointer("/proxy_server_request/headers").unwrap();
    let metadata = data.pointer("/metadata/headers").unwrap();
    assert_eq!(proxy["x-user"], "owner");
    assert_eq!(metadata["x-user"], "owner");
    assert!(proxy.get("x-vendor-token").is_none());
    assert!(metadata.get("x-vendor-token").is_none());
    assert_eq!(
        proxy.get(redaction_header).and_then(JsonValue::as_str),
        opt_out
    );
    assert_eq!(
        metadata.get(redaction_header).and_then(JsonValue::as_str),
        opt_out
    );
    let logged = serde_json::to_value(&output.logging.litellm_params).unwrap();
    let callback_headers = logged.pointer("/metadata/headers").unwrap();
    assert_eq!(
        callback_headers
            .get(redaction_header)
            .and_then(JsonValue::as_str),
        opt_out
    );
    assert!(data.get("secret_fields").is_none());
    let raw = serde_json::to_string(&data).unwrap();
    assert!(!raw.contains("upstream-secret"));
    assert!(!raw.contains("gateway-key"));
}
