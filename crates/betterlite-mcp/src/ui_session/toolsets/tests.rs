#![cfg(test)]
use super::restricts_mcp;
use crate::tool_access::tests::support::{auth, strings};
use crate::ui_session::tests::session;
use rstest::rstest;

#[rstest]
#[case::empty(r#"{"object_permission_id":"p"}"#, false)]
#[case::empty_fields(r#"{"object_permission_id":"p","mcp_servers":[],"mcp_toolsets":[],"mcp_tool_permissions":{},"mcp_access_groups":[]}"#, false)]
#[case::servers(r#"{"object_permission_id":"p","mcp_servers":["s"]}"#, true)]
#[case::toolsets(r#"{"object_permission_id":"p","mcp_toolsets":["t"]}"#, true)]
#[case::tools(
    r#"{"object_permission_id":"p","mcp_tool_permissions":{"s":[]}}"#,
    true
)]
#[case::groups(r#"{"object_permission_id":"p","mcp_access_groups":["g"]}"#, true)]
fn any_mcp_field_restricts(#[case] text: &str, #[case] expected: bool) {
    let row = serde_json::from_str(text).unwrap();
    assert_eq!(restricts_mcp(Some(&row)), expected);
    assert!(!restricts_mcp(None));
}
#[tokio::test]
async fn own_scope_blocks_inheritance() {
    let mut dashboard = session();
    dashboard.reads.team = Some(
        serde_json::from_str(r#"{"object_permission_id":"team","mcp_toolsets":["inherited"]}"#)
            .unwrap(),
    );
    let key = auth(r#"{"team_id":"team"}"#);
    assert_eq!(
        dashboard.granted_toolset_ids(&key).await,
        strings(&["inherited"]).into_iter().collect()
    );
    dashboard.access.settings.require_key_mcp_access_defined = true;
    assert!(dashboard.granted_toolset_ids(&key).await.is_empty());
    dashboard.access.settings.require_key_mcp_access_defined = false;
    let scoped = auth(
        r#"{"team_id":"team","object_permission":{"object_permission_id":"own","mcp_servers":["server"]}}"#,
    );
    assert!(dashboard.granted_toolset_ids(&scoped).await.is_empty());
    let missing = auth(r#"{"team_id":"team","object_permission_id":"gone"}"#);
    assert!(dashboard.granted_toolset_ids(&missing).await.is_empty());
}
#[rstest]
#[case::own_fault("own")]
#[case::team_fault("team")]
#[tokio::test]
async fn unreadable_source_grants_nothing(#[case] fault: &'static str) {
    let mut dashboard = session();
    dashboard.reads.fault = Some(fault);
    let caller = auth(r#"{"team_id":"team","object_permission_id":"p"}"#);
    assert!(dashboard.own_toolset_ids(&caller).await.unwrap().is_empty());
    assert!(dashboard.inherited_toolset_ids(&caller).await.is_empty());
}
#[tokio::test]
async fn keyless_sources_always_inherit() {
    use crate::tool_access::tests::support::{admitted, team_access};
    let mut dashboard = session();
    dashboard.access = team_access(&["server"]);
    dashboard.access.settings.require_key_mcp_access_defined = true;
    dashboard.reads.team = Some(
        serde_json::from_str(
            r#"{"object_permission_id":"team","mcp_toolsets":["inherited","inherited"]}"#,
        )
        .unwrap(),
    );
    let caller = admitted(false).await;
    assert_eq!(
        dashboard.granted_toolset_ids(&caller).await,
        strings(&["inherited"]).into_iter().collect()
    );
    let own = auth(r#"{"object_permission":{"object_permission_id":"p","mcp_toolsets":["own"]}}"#);
    assert_eq!(
        dashboard.granted_toolset_ids(&own).await,
        strings(&["own"]).into_iter().collect()
    );
    let empty = auth(r#"{"object_permission":{"object_permission_id":"p"}}"#);
    assert_eq!(dashboard.own_toolset_ids(&empty).await, None);
}
#[tokio::test]
async fn noninheriting_sources_skip_reads() {
    let dashboard = session();
    let caller = auth(r#"{"team_id":"team"}"#);
    assert!(
        dashboard
            .context_toolset_ids(&caller, false)
            .await
            .is_empty()
    );
    assert!(
        dashboard
            .context_toolset_ids(&auth("{}"), true)
            .await
            .is_empty()
    );
    assert!(dashboard.reads.calls.lock().unwrap().is_empty());
}
#[tokio::test]
async fn own_failure_leaves_other_sources() {
    use crate::tool_access::tests::support::team_access;
    use betterlite_auth::source_auth::fixtures::admitted_subject;
    let mut dashboard = session();
    dashboard.access = team_access(&["server"]);
    dashboard.reads.fault = Some("own");
    dashboard.reads.team = Some(
        serde_json::from_str(r#"{"object_permission_id":"team","mcp_toolsets":["team-set"]}"#)
            .unwrap(),
    );
    let caller = admitted_subject(
        serde_json::from_str(r#"{"user_id":"human","object_permission_id":"own"}"#).unwrap(),
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        dashboard.granted_toolset_ids(&caller).await,
        strings(&["team-set"]).into_iter().collect()
    );
}
