use super::{
    Arc, Caller, INITIAL_INSTRUCTIONS, ReplicaPair, Router, Uuid, discover, master_key_config,
    mount_public, register_readers, seed_toolset, serve_instructions, state_over, toolset_request,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use rstest::rstest;
use serde_json::json;

const GRANTED: &[&str] = &["inventory-hidden", "inventory-lookup", "test_srv-lookup"];

#[rstest]
#[case::granted("127.0.0.1", "inventory", &[], GRANTED)]
#[case::external("203.0.113.1", "inventory", &[], &[])]
#[case::opted_out("127.0.0.1", "no-mcp-servers", &[], &[])]
#[case::access_group("127.0.0.1", "inventory", &["read/TEST_SRV"], GRANTED)]
#[case::external_group("203.0.113.1", "inventory", &["read/TEST_SRV"], &[])]
#[tokio::test]
async fn toolset_key_scope(
    #[case] ip: &str,
    #[case] server: &str,
    #[case] groups: &[&str],
    #[case] expected: &[&str],
) {
    let pair = ReplicaPair::open().await;
    let state = state_over(&master_key_config(), Some(pair.stores.clone()));
    let (address, mut tasks) = serve_instructions(INITIAL_INSTRUCTIONS).await;
    let app = mount_public(Router::new(), &state);
    register_readers(&state, address).await;
    seed_toolset(&state, "curated").await;
    let request = serde_json::from_str(&toolset_request("curated")).unwrap();
    let caller = Caller {
        auth: Arc::new(member(server, groups)),
        address: Some(ip.to_owned()),
    };
    let listing = discover(&state, &request, Some(&caller), Uuid::new_v4)
        .await
        .unwrap()
        .unwrap();
    let tools = listing.call.tools.unwrap_or_default();
    let mut names: Vec<_> = tools
        .iter()
        .map(|tool| {
            let fields = tool.0.as_object().unwrap();
            fields.get("name").unwrap().as_str().unwrap()
        })
        .collect();
    names.sort_unstable();
    assert_eq!(names, expected);
    drop(app);
    tasks.shutdown().await;
    drop(state);
    pair.close().await;
}

fn member(server: &str, groups: &[&str]) -> UserAPIKeyAuth {
    let fields = serde_json::from_value(json!({
        "user_id": "member",
        "api_key": "sk-test",
        "object_permission": {
            "object_permission_id": "member-grants",
            "mcp_servers": [server],
            "mcp_access_groups": groups,
            "mcp_toolsets": ["id-12"],
            "mcp_tool_permissions": {"inventory": ["hidden"], "test_srv": ["lookup"]}
        }
    }))
    .unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}
