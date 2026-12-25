#![cfg(test)]
use super::{session_permission, tool_fault};
use betterlite_mcp::auth::object_permission_hydration::error::EntitlementError;
use betterlite_mcp::tool_access::ToolReadError;
use betterlite_mcp::ui_session::SessionReadError;
use std::io::Error;

#[test]
fn read_errors_keep_their_kind() {
    let error = Error::other("read failed");
    assert!(
        matches!(tool_fault(EntitlementError::Read { source: error }), ToolReadError::Failed(message) if message == "read failed")
    );
    assert!(
        matches!(session_permission(Err(Error::other("session failed"))).unwrap_err(), SessionReadError::Failed(message) if message == "session failed")
    );
}
mod reads;
use super::{LiveSessionReads, LiveToolReads};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::tool_access::ToolReads as _;
use betterlite_mcp::ui_session::SessionReads as _;
use reads::Reads;
#[tokio::test]
async fn production_reads_and_unloadable() {
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(r#"{"team_id":"team","object_permission":{"object_permission_id":"p","mcp_toolsets":["gone"],"mcp_tool_permissions":{"server":["read"]}}}"#).unwrap())).unwrap();
    let tools = LiveToolReads {
        permissions: Reads,
        registry: Reads,
    };
    let row = tools.key_object_permission(&caller).unwrap();
    assert_eq!(row.object_permission_id, "p");
    assert_eq!(
        tools.expand_tool_permissions(row.mcp_tool_permissions.as_ref()),
        row.mcp_tool_permissions.clone().unwrap()
    );
    assert!(matches!(
        tools
            .toolset_tools_for_server(Some(&row), "server", false)
            .await
            .unwrap_err(),
        ToolReadError::Unloadable(_)
    ));
    assert!(matches!(
        tools.team_object_permission(&caller).await.unwrap_err(),
        ToolReadError::Failed(_)
    ));
    assert_eq!(
        tools.operator_open_server_ids(&caller).await.unwrap(),
        vec!["open"]
    );
    let sessions = LiveSessionReads { permissions: Reads };
    assert_eq!(
        sessions
            .key_object_permission_hydrated(&caller)
            .await
            .unwrap(),
        Some(row)
    );
    assert!(matches!(
        sessions.team_object_permission(&caller).await.unwrap_err(),
        SessionReadError::Failed(_)
    ));
}
