#![cfg(test)]
use crate::tool_access::tests::support::{auth, strings};
use crate::tool_access::tests::tools::{key, resolver};
use rstest::rstest;

#[rstest]
#[case::both(r#"["a","b"]"#, r#"["b","c"]"#, Some(vec!["b"]))]
#[case::empty_key("[]", r#"["b"]"#, Some(vec!["b"]))]
#[case::empty_team(r#"["a"]"#, "[]", Some(vec!["a"]))]
#[case::empty_both("[]", "[]", Some(vec![]))]
#[case::disjoint(r#"["a"]"#, r#"["b"]"#, Some(vec![]))]
#[tokio::test]
async fn combines_key_and_team(
    #[case] own: &str,
    #[case] team: &str,
    #[case] expected: Option<Vec<&str>>,
) {
    let mut handler = resolver();
    handler.tools.team = Some(
        serde_json::from_str(&format!(
            r#"{{"object_permission_id":"team","mcp_tool_permissions":{{"server":{team}}}}}"#
        ))
        .unwrap(),
    );
    let result = handler
        .allowed_tools_for_server("server", Some(&key(own)), false)
        .await
        .unwrap();
    assert_eq!(result, expected.map(|names| strings(&names)));
}
#[rstest]
#[case::ordinary("team", false, None)]
#[case::keyless("team", true, Some(vec![]))]
#[case::unloadable("unloadable", false, Some(vec![]))]
#[tokio::test]
async fn guards_read_faults(
    #[case] fault: &'static str,
    #[case] keyless: bool,
    #[case] expected: Option<Vec<String>>,
) {
    let mut handler = resolver();
    handler.tools.fault = Some(fault);
    assert_eq!(
        handler
            .allowed_tools_for_server("server", Some(&auth("{}")), keyless)
            .await
            .unwrap(),
        expected
    );
}
#[tokio::test]
async fn no_auth_and_exact_tool_check() {
    let handler = resolver();
    assert_eq!(
        handler
            .allowed_tools_for_server("server", None, false)
            .await
            .unwrap(),
        None
    );
    assert!(
        handler
            .is_tool_allowed_for_server("a", "server", Some(&key(r#"["a"]"#)))
            .await
            .unwrap()
    );
    assert!(
        !handler
            .is_tool_allowed_for_server("server-a", "server", Some(&key(r#"["a"]"#)))
            .await
            .unwrap()
    );
}
#[tokio::test]
async fn toolsets_and_ceiling_order() {
    let handler = resolver();
    let caller = auth(
        r#"{"end_user_id":"end","user_id":"human","agent_id":"agent","org_id":"org","object_permission":{"object_permission_id":"p","mcp_toolsets":["set"]}}"#,
    );
    {
        let mut state = handler.access.reads.0.lock().unwrap();
        state
            .scope
            .insert("server".to_owned(), strings(&["a", "b", "c"]));
        state
            .ceilings
            .insert("end".to_owned(), strings(&["a", "b"]));
        state.ceilings.insert("user".to_owned(), strings(&["b"]));
        state
            .ceilings
            .insert("agent".to_owned(), strings(&["b", "c"]));
        state
            .ceilings
            .insert("org".to_owned(), strings(&["b", "z"]));
    }
    assert_eq!(
        handler
            .allowed_tools_for_server("server", Some(&caller), false)
            .await
            .unwrap(),
        Some(strings(&["b"]))
    );
    assert_eq!(
        handler.access.reads.0.lock().unwrap().calls,
        strings(&[
            "scope:[\"set\"]:false",
            "end",
            "user",
            "caller",
            "agent",
            "org"
        ])
    );
}
#[tokio::test]
async fn ceiling_unloadable_denies_key() {
    use super::guard;
    use crate::auth::object_permission_hydration::error::UnloadableEntitlementError;
    use crate::ceilings::error::CeilingsError;
    use crate::tool_access::ToolAccessError;
    use std::convert::Infallible;
    let error: ToolAccessError<Infallible, Infallible> = ToolAccessError::Ceiling(
        CeilingsError::Unloadable(UnloadableEntitlementError::toolsets(&strings(&["lost"]))),
    );
    assert_eq!(guard(Err(error), &auth("{}"), false), Some(vec![]));
}
#[tokio::test]
async fn direct_and_toolset_grants_union() {
    use betterlite_auth::source_auth::{fixtures::admitted_subject, scoped_source_auth};
    let mut handler = resolver();
    handler.tools.team = Some(serde_json::from_str(r#"{"object_permission_id":"team","mcp_tool_permissions":{"server":["b","c"]},"mcp_toolsets":["team-set"]}"#).unwrap());
    handler
        .tools
        .sets
        .insert("server".to_owned(), strings(&["a"]));
    handler
        .access
        .reads
        .0
        .lock()
        .unwrap()
        .scope
        .insert("server".to_owned(), strings(&["b"]));
    let subject = admitted_subject(serde_json::from_str(r#"{"object_permission":{"object_permission_id":"own","mcp_tool_permissions":{"server":["a"]},"mcp_toolsets":["key-set"]}}"#).unwrap(), None, true).unwrap();
    let caller = scoped_source_auth(&subject, Some("team"), None, true);
    assert_eq!(
        handler
            .allowed_tools_for_server("server", Some(&caller), false)
            .await
            .unwrap(),
        Some(strings(&["a", "b"]))
    );
    assert!(
        handler
            .access
            .reads
            .0
            .lock()
            .unwrap()
            .calls
            .contains(&"scope:[\"key-set\"]:true".to_owned())
    );
    assert!(
        handler
            .tools
            .calls
            .lock()
            .unwrap()
            .contains(&"sets:true".to_owned())
    );
}
#[tokio::test]
async fn keyless_user_skip_and_org_fault() {
    let handler = resolver();
    handler.access.reads.0.lock().unwrap().fault = Some("org".to_owned());
    let caller = auth(r#"{"user_id":"human","org_id":"org"}"#);
    assert_eq!(
        handler
            .single_credential_tools("server", &caller, true)
            .await
            .unwrap(),
        Some(vec![])
    );
    assert!(
        !handler
            .access
            .reads
            .0
            .lock()
            .unwrap()
            .calls
            .contains(&"user".to_owned())
    );
    assert_eq!(
        handler
            .single_credential_tools("server", &caller, false)
            .await
            .unwrap(),
        None
    );
}
