#![cfg(test)]
use crate::tool_access::tests::support::{admitted, strings, team_access};
use crate::tool_access::tests::tools::resolver;
use betterlite_auth::source_auth::fixtures::admitted_subject;
use std::collections::{BTreeMap, BTreeSet};

#[tokio::test]
async fn open_own_source_keeps_ceiling() {
    let mut handler = resolver();
    handler.tools.open = strings(&["server"]);
    handler
        .access
        .reads
        .0
        .lock()
        .unwrap()
        .ceilings
        .insert("org".to_owned(), strings(&["b", "a"]));
    let caller = admitted(false).await;
    let sources = Box::pin(handler.access.admitted_source_grants(&caller, None))
        .await
        .unwrap();
    assert_eq!(sources.len(), 1);
    assert!(sources.first().unwrap().servers.is_empty());
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &caller, None))
            .await
            .unwrap(),
        Some(strings(&["a", "b"]))
    );
    handler.tools.open.clear();
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &caller, None))
            .await
            .unwrap(),
        Some(vec![])
    );
}
#[tokio::test]
async fn admitted_dispatch_skips_key_team() {
    let mut handler = resolver();
    handler.access = team_access(&["server"]);
    handler.tools.fault = Some("admitted");
    let caller = admitted(false).await;
    assert_eq!(
        Box::pin(handler.allowed_tools_for_server("server", Some(&caller), false))
            .await
            .unwrap(),
        None
    );
    handler.tools.fault = Some("open");
    assert_eq!(
        Box::pin(handler.allowed_tools_for_server("server", Some(&caller), false))
            .await
            .unwrap(),
        Some(vec![])
    );
}
#[tokio::test]
async fn team_grant_and_unrestricted_union() {
    let mut handler = resolver();
    handler.access = team_access(&["server"]);
    let caller = admitted(false).await;
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &caller, None))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &caller, Some(&BTreeSet::new())))
            .await
            .unwrap(),
        Some(vec![])
    );
}
#[tokio::test]
async fn scope_narrows_both_return_paths() {
    let mut handler = resolver();
    let caller = admitted_subject(BTreeMap::new(), Some("scope".to_owned()), false).unwrap();
    handler
        .access
        .reads
        .0
        .lock()
        .unwrap()
        .scope
        .insert("server".to_owned(), strings(&["b", "a", "a"]));
    assert_eq!(
        handler
            .narrow_to_toolset(None, "server", &caller)
            .await
            .unwrap(),
        Some(strings(&["a", "b"]))
    );
    assert_eq!(
        handler
            .narrow_to_toolset(Some(strings(&["b", "z"])), "server", &caller)
            .await
            .unwrap(),
        Some(strings(&["b"]))
    );
    assert_eq!(
        handler
            .narrow_to_toolset(None, "other", &caller)
            .await
            .unwrap(),
        Some(vec![])
    );
    handler.tools.open = strings(&["server"]);
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &caller, None))
            .await
            .unwrap(),
        Some(strings(&["a", "b"]))
    );
}
#[tokio::test]
async fn source_fault_cannot_win_union() {
    let mut handler = resolver();
    handler.access = team_access(&["server"]);
    handler.tools.fault = Some("team");
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &admitted(false).await, None))
            .await
            .unwrap(),
        Some(vec![])
    );
}
#[tokio::test]
async fn unrestricted_source_skips_later_tools() {
    let mut handler = resolver();
    handler.access = team_access(&["server"]);
    let caller = admitted_subject(serde_json::from_str(r#"{"user_id":"human","object_permission":{"object_permission_id":"p","mcp_servers":["server"]}}"#).unwrap(), None, false).unwrap();
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &caller, None))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        *handler.tools.calls.lock().unwrap(),
        strings(&["key:None", "team:None", "sets:false"])
    );
}
#[tokio::test]
async fn admin_open_reaches_only_own_source() {
    use crate::tool_access::tests::support::auth;
    let mut handler = resolver();
    handler.access = team_access(&["other"]);
    let caller = auth(r#"{"user_id":"human","user_role":"proxy_admin"}"#);
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &caller, None))
            .await
            .unwrap(),
        None
    );
    handler.tools.open = strings(&["server"]);
    handler.tools.fault = Some("team");
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &caller, None))
            .await
            .unwrap(),
        Some(vec![])
    );
    assert!(
        !handler
            .tools
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.contains("Some"))
    );
}
#[tokio::test]
async fn source_union_is_sorted_and_scoped() {
    let mut handler = resolver();
    handler.access = team_access(&["server"]);
    handler.tools.team = Some(
        serde_json::from_str(
            r#"{"object_permission_id":"team","mcp_tool_permissions":{"server":["a","b"]}}"#,
        )
        .unwrap(),
    );
    let fields = serde_json::from_str(r#"{"user_id":"human","object_permission":{"object_permission_id":"p","mcp_servers":["server"],"mcp_tool_permissions":{"server":["z","b"]}}}"#).unwrap();
    let caller = admitted_subject(fields, None, false).unwrap();
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &caller, None))
            .await
            .unwrap(),
        Some(strings(&["a", "b", "z"]))
    );
    let scoped_fields = serde_json::from_str(r#"{"user_id":"human","object_permission":{"object_permission_id":"p","mcp_servers":["server"],"mcp_tool_permissions":{"server":["z","b"]}}}"#).unwrap();
    let scoped = admitted_subject(scoped_fields, Some("scope".to_owned()), false).unwrap();
    handler
        .access
        .reads
        .0
        .lock()
        .unwrap()
        .scope
        .insert("server".to_owned(), strings(&["b"]));
    assert_eq!(
        Box::pin(handler.admitted_subject_tools("server", &scoped, None))
            .await
            .unwrap(),
        Some(strings(&["b"]))
    );
}
