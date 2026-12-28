#![cfg(test)]

use super::{PreCall as _, PreCallInput, RestPreCall};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::mcp::rest::tools::{McpState, Ports};
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::route_type::RouteType;
use crate::routes::tests::state_for;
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
#[case::ordinary_host("general_settings: {user_header_name: X-User}", "gateway.example")]
#[case::host_is_key(
    "general_settings: {user_header_name: X-User, litellm_key_header_name: Host}",
    "localhost"
)]
#[tokio::test]
async fn pre_call_filters_live_credentials(#[case] config_text: &str, #[case] logged_host: &str) {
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
    let (parts, ()) = Request::post("/mcp-rest/tools/call")
        .header(AUTHORIZATION, "Bearer gateway-key")
        .header(HOST, "gateway.example")
        .header("X-Vendor-Token", "upstream-secret")
        .header("X-User", "owner")
        .body(())
        .unwrap()
        .into_parts();
    let key = default_management_auth(None).unwrap();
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
    assert!(data.get("secret_fields").is_none());
    let raw = serde_json::to_string(&data).unwrap();
    assert!(!raw.contains("upstream-secret"));
    assert!(!raw.contains("gateway-key"));
}
