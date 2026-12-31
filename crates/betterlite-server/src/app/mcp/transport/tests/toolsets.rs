use super::{
    Arc, Caller, INITIAL_INSTRUCTIONS, ReplicaPair, Router, Uuid, discover, master_key_config,
    mount_public, register_readers, seed_toolset, serve_instructions, state_over, toolset_request,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use rstest::rstest;
use serde_json::json;

#[rstest]
#[case::granted("127.0.0.1", "inventory", true)]
#[case::external("203.0.113.1", "inventory", false)]
#[case::opted_out("127.0.0.1", "no-mcp-servers", false)]
#[tokio::test]
async fn toolset_key_scope(#[case] ip: &str, #[case] server: &str, #[case] visible: bool) {
    let pair = ReplicaPair::open().await;
    let state = state_over(&master_key_config(), Some(pair.stores.clone()));
    let (address, mut tasks) = serve_instructions(INITIAL_INSTRUCTIONS).await;
    let app = mount_public(Router::new(), &state);
    register_readers(&state, address).await;
    seed_toolset(&state, "curated").await;
    let request = serde_json::from_str(&toolset_request("curated")).unwrap();
    let caller = Caller {
        auth: Arc::new(member(server)),
        address: Some(ip.to_owned()),
    };
    let listing = discover(&state, &request, Some(&caller), Uuid::new_v4)
        .await
        .unwrap()
        .unwrap();
    let tools = serde_json::to_string(&listing.call.tools).unwrap();
    assert_eq!(tools.contains("inventory-lookup"), visible, "{tools}");
    assert_eq!(tools.contains("inventory-hidden"), visible, "{tools}");
    assert!(!tools.contains("test_srv-lookup"), "{tools}");
    drop(app);
    tasks.shutdown().await;
    drop(state);
    pair.close().await;
}

fn member(server: &str) -> UserAPIKeyAuth {
    let fields = serde_json::from_value(json!({
        "user_id": "member",
        "api_key": "sk-test",
        "object_permission": {
            "object_permission_id": "member-grants",
            "mcp_servers": [server],
            "mcp_toolsets": ["id-12"],
            "mcp_tool_permissions": {"inventory": ["hidden"], "test_srv": ["lookup"]}
        }
    }))
    .unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}
