#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_server_mcp::mcp::catalog_guard::guard::{
    GuardrailCallContext, GuardrailCallType, GuardrailHook as _,
};

use crate::app::mcp::rest::tools::{Ports, list_state};
use crate::app::mcp::state::McpState;
use crate::routes::tests::state_for;

#[tokio::test]
async fn pin_scan_uses_the_caller_and_shared_registry() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader
        .load("general_settings: {mcp_client_side_auth_header_name: x-docs-auth}")
        .unwrap();
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    let data = serde_json::from_str(r#"{"user_id":"reviewer"}"#).unwrap();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(data)).unwrap();
    let listing = list_state(Arc::new(ports), Some(&auth));
    assert!(Arc::ptr_eq(
        &listing.registry,
        &state.shared.mcp_registry.servers
    ));
    assert_eq!(listing.scan.client_side_auth_header_name, "x-docs-auth");
    let context = GuardrailCallContext {
        call_type: GuardrailCallType::ListMcpTools,
        guardrails_only: true,
        tool_name: "lookup",
        server_name: "docs",
        rate_limit_server_name: "docs",
        caller: None,
        headers: &BTreeMap::new(),
        description: "Search documents",
        input_schema: &BTreeMap::new(),
    };
    let result = listing.hook.pre_call_hook(context).await.unwrap().unwrap();
    assert_eq!(
        result.get("user_api_key_user_id"),
        Some(&JsonValue::String("reviewer".to_owned()))
    );
}
