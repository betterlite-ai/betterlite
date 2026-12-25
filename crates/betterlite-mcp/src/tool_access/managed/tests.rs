#![cfg(test)]
use crate::access::AccessError;
use crate::tool_access::ToolAccessError;
use crate::tool_access::tests::support::{auth, strings, team_access};
use crate::tool_access::tests::tools::{managed, resolver};
use rstest::rstest;

#[rstest]
#[case::absent("null", Some(vec!["a","b","server"]))]
#[case::autonomous(r#"{"agent_id":"agent","mode":"autonomous"}"#, Some(vec!["a","b","server"]))]
#[case::delegated(r#"{"agent_id":"agent","mode":"delegated","user_id":"human"}"#, Some(vec!["b"]))]
#[case::no_user(r#"{"agent_id":"agent","mode":"delegated"}"#, Some(vec![]))]
#[tokio::test]
async fn own_and_delegated_tools(#[case] context: &str, #[case] expected: Option<Vec<&str>>) {
    let mut handler = resolver();
    handler.access = team_access(&["server"]);
    {
        let mut state = handler.access.reads.0.lock().unwrap();
        state
            .ceilings
            .insert("agent".to_owned(), strings(&["server", "b", "a"]));
        state.human = Some(auth(
            r#"{"user_id":"human","object_permission":{"object_permission_id":"p","mcp_servers":["server"],"mcp_tool_permissions":{"server":["b","c"]}}}"#,
        ));
    };
    assert_eq!(
        Box::pin(super::resolve(&handler, "server", &managed(context)))
            .await
            .unwrap(),
        expected.as_ref().map(|names| strings(names))
    );
    assert_eq!(
        Box::pin(handler.managed_agent_tools("server", &managed(context)))
            .await
            .unwrap(),
        expected.map(|names| strings(&names))
    );
    assert_eq!(
        Box::pin(handler.managed_agent_tools("outside", &managed(context)))
            .await
            .unwrap(),
        Some(vec![])
    );
}
#[rstest]
#[case::server("managed", "Agent MCP policy is unavailable")]
#[case::tool("open", "Agent tool policy is unavailable")]
#[tokio::test]
async fn managed_failure_is_returned(#[case] fault: &'static str, #[case] message: &str) {
    let mut handler = resolver();
    handler.tools.fault = Some(fault);
    {
        let mut state = handler.access.reads.0.lock().unwrap();
        state.fault = Some(fault.to_owned());
        state
            .ceilings
            .insert("agent".to_owned(), strings(&["server"]));
        state.human = Some(auth(
            r#"{"user_id":"human","object_permission":{"object_permission_id":"p","mcp_servers":["server"]}}"#,
        ));
    };
    let caller = managed(r#"{"agent_id":"agent","mode":"delegated","user_id":"human"}"#);
    let ToolAccessError::Access(AccessError::Identity(failure)) =
        Box::pin(handler.allowed_tools_for_server("server", Some(&caller), false))
            .await
            .unwrap_err()
    else {
        panic!("expected identity failure");
    };
    assert_eq!(failure.message, message);
}
#[rstest]
#[case::unrestricted_agent(r#"["*"]"#, r#"{"server":["b"]}"#, Some(vec!["b"]))]
#[case::unrestricted_human(r#"["b","a"]"#, "null", Some(vec!["a","b"]))]
#[case::both_unrestricted(r#"["*"]"#, "{}", None)]
#[tokio::test]
async fn unrestricted_managed_sides(
    #[case] agent: &str,
    #[case] human: &str,
    #[case] expected: Option<Vec<&str>>,
) {
    let mut handler = resolver();
    handler.access = team_access(&["server"]);
    {
        let mut state = handler.access.reads.0.lock().unwrap();
        state
            .ceilings
            .insert("agent".to_owned(), serde_json::from_str(agent).unwrap());
        state.human = Some(auth(&format!(
            r#"{{"user_id":"human","object_permission":{{"object_permission_id":"p","mcp_servers":["server"],"mcp_tool_permissions":{human}}}}}"#
        )));
    };
    let caller = managed(r#"{"agent_id":"agent","mode":"delegated","user_id":"human"}"#);
    assert_eq!(
        Box::pin(super::resolve(&handler, "server", &caller))
            .await
            .unwrap(),
        expected.map(|names| strings(&names))
    );
}
#[tokio::test]
async fn delegated_team_is_included() {
    use betterlite_auth::source_auth::billed_auth;
    let mut handler = resolver();
    handler.access = team_access(&["server"]);
    {
        let mut state = handler.access.reads.0.lock().unwrap();
        state
            .ceilings
            .insert("agent".to_owned(), strings(&["b", "a"]));
        state.human = Some(auth(r#"{"user_id":"human"}"#));
    };
    let key = managed(r#"{"agent_id":"agent","mode":"delegated","user_id":"human"}"#);
    let caller = billed_auth(&key, "team", None);
    assert_eq!(
        Box::pin(super::resolve(&handler, "server", &caller))
            .await
            .unwrap(),
        Some(strings(&["a", "b"]))
    );
}
