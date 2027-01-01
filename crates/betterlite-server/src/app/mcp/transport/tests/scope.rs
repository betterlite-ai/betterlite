use super::{
    Duration, McpState, RegistrySettings, ReplicaPair, Router, ServerRegistry, install,
    master_key_config, mount_public, mounted_backend, reader, register, state_for, state_over,
};
use crate::auth_context::testing::caller_through_key_stage;
use betterlite_server_mcp::mcp::ops_gateway::backend::{GatewayBackend as _, ScopedCall};
use futures_util::FutureExt as _;
use rstest::rstest;
use tokio::time::timeout;

#[tokio::test]
async fn policy_change_during_grants() {
    let pair = ReplicaPair::open().await;
    let state = state_over(&master_key_config(), Some(pair.stores.clone()));
    let app = mount_public(Router::new(), &state);
    let backend = mounted_backend(&McpState::shared(&state).backend).unwrap();
    let mut server = reader("127.0.0.1:8000".parse().unwrap());
    register(&state, server.clone()).await;
    let caller = caller_through_key_stage(r#"{"user_id":"member"}"#);
    let key = caller.principal.source_key.0.unwrap();
    let mut pending = backend.request_scope(ScopedCall {
        auth: Some(&key),
        names: None,
        client_ip: Some("203.0.113.1"),
    });
    // The uncached submitted-server query suspends after reading allow_all_keys.
    assert!(pending.as_mut().now_or_never().is_none());
    server.fields.available_on_public_internet = true;
    server.fields.allow_all_keys = false;
    register(&state, server).now_or_never().unwrap();
    assert!(pending.await.unwrap().is_empty());
    drop((backend, app, state));
    pair.close().await;
}

#[tokio::test]
async fn group_added_as_server_closes() {
    let pair = ReplicaPair::open().await;
    let state = state_over(&master_key_config(), Some(pair.stores.clone()));
    let app = mount_public(Router::new(), &state);
    let backend = mounted_backend(&McpState::shared(&state).backend).unwrap();
    let mut server = reader("127.0.0.1:8000".parse().unwrap());
    server.fields.available_on_public_internet = true;
    server.fields.allow_all_keys = false;
    register(&state, server.clone()).await;
    let caller = caller_through_key_stage(
        r#"{"user_id":"member","object_permission":{"object_permission_id":"grants","mcp_access_groups":["readers"]}}"#,
    );
    let call = |ip| ScopedCall {
        auth: caller.principal.source_key.0.as_ref(),
        names: None,
        client_ip: Some(ip),
    };
    let mut pending = backend.request_scope(call("203.0.113.1"));
    // The submitted-server query suspends before the key's access groups are expanded.
    assert!(pending.as_mut().now_or_never().is_none());
    server.fields.available_on_public_internet = false;
    server.fields.access_groups = Some(vec!["readers".to_owned()]);
    register(&state, server).now_or_never().unwrap();
    assert!(pending.await.unwrap().is_empty());
    assert!(
        backend
            .request_scope(call("203.0.113.1"))
            .await
            .unwrap()
            .is_empty()
    );
    let internal = backend.request_scope(call("127.0.0.1")).await.unwrap();
    assert_eq!(internal.first().unwrap().fields.server_id, "test_srv");
    drop((backend, app, state));
    pair.close().await;
}

#[tokio::test]
async fn queued_writer_after_scope_read() {
    let state = state_for(&master_key_config());
    let _app = mount_public(Router::new(), &state);
    install(&state).await;
    let backend = mounted_backend(&McpState::shared(&state).backend).unwrap();
    let mut scope = backend.request_scope(ScopedCall {
        auth: None,
        names: None,
        client_ip: Some("203.0.113.1"),
    });
    let registry = &state.shared.mcp_registry.servers;
    let mut update = Box::pin(install(&state));
    {
        let first = registry.write().await;
        assert!(scope.as_mut().now_or_never().is_none());
        assert!(update.as_mut().now_or_never().is_none());
        drop(first);
    }
    // A second read would queue behind the update and time out.
    let servers = timeout(Duration::from_secs(2), scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(servers.first().unwrap().fields.server_id, "inventory");
    update.await;
}

#[rstest]
#[case::database_group("readers", 1)]
#[case::shadowed_config_group("former", 0)]
#[tokio::test]
async fn group_filter_uses_active_row(#[case] group: &str, #[case] count: usize) {
    let state = state_for(&master_key_config());
    let _app = mount_public(Router::new(), &state);
    let backend = mounted_backend(&McpState::shared(&state).backend).unwrap();
    let mut configured = reader("127.0.0.1:8000".parse().unwrap());
    configured.fields.available_on_public_internet = true;
    configured.fields.allow_all_keys = false;
    configured.fields.access_groups = Some(vec!["former".to_owned()]);
    let mut database = configured.clone();
    database.fields.access_groups = Some(vec!["readers".to_owned()]);
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *state.shared.mcp_registry.servers.write().await =
        ServerRegistry::new(settings, vec![configured], vec![database]);
    let caller = caller_through_key_stage(
        r#"{"user_id":"member","object_permission":{"object_permission_id":"grants","mcp_access_groups":["readers"]}}"#,
    );
    let servers = backend
        .request_scope(ScopedCall {
            auth: caller.principal.source_key.0.as_ref(),
            names: Some(&[group.to_owned()]),
            client_ip: Some("203.0.113.1"),
        })
        .await
        .unwrap();
    assert_eq!(servers.len(), count);
}
