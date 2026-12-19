#![cfg(test)]
use crate::access::tests::support::{access, auth, strings};
use crate::access::{AccessScope, ServerAccess};
use rstest::rstest;

#[rstest]
#[case::unscoped(None, &[], (false, false), &[], AccessScope::Unscoped)]
#[case::explicit_empty(Some([].as_slice()), &[], (false, false), &[], AccessScope::Scoped)]
#[case::key(Some(["a"].as_slice()), &[], (false, false), &["a"], AccessScope::Scoped)]
#[case::inherit(None, &["a"], (false, false), &["a"], AccessScope::Scoped)]
#[case::intersect(Some(["a","b"].as_slice()), &["b","c"], (false, false), &["b"], AccessScope::Scoped)]
#[case::require(None, &["a"], (true, false), &[], AccessScope::Scoped)]
#[case::source(None, &["a"], (true, true), &["a"], AccessScope::Scoped)]
#[case::opt_out(Some(["no-mcp-servers","a"].as_slice()), &["b"], (false, false), &[], AccessScope::Scoped)]
#[tokio::test]
async fn key_and_team_scope(
    #[case] key: Option<&[&str]>,
    #[case] team: &[&str],
    #[case] modes: (bool, bool),
    #[case] expected: &[&str],
    #[case] scope: AccessScope,
) {
    let mut resolver = access();
    let (require, keyless) = modes;
    resolver.settings.require_key_mcp_access_defined = require;
    resolver
        .reads
        .0
        .lock()
        .unwrap()
        .grants
        .insert("team".to_owned(), strings(team));
    let permission = key.map_or_else(
        || "null".to_owned(),
        |servers| {
            format!(
                r#"{{"object_permission_id":"key","mcp_servers":{}}}"#,
                serde_json::to_string(servers).unwrap()
            )
        },
    );
    let key_auth = auth(&format!(
        r#"{{"team_id":"team","object_permission":{permission}}}"#
    ));
    assert_eq!(
        resolver
            .server_access(Some(&key_auth), keyless)
            .await
            .unwrap(),
        ServerAccess {
            server_ids: strings(expected),
            scope
        }
    );
}

#[tokio::test]
async fn groups_are_additive_and_results_are_distinct() {
    let resolver = access();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.grants.insert("team".to_owned(), strings(&["b"]));
        state.extras = strings(&["extra", "extra", "b"]);
    };
    let key = auth(
        r#"{"team_id":"team","access_group_ids":["g"],"object_permission":{"object_permission_id":"key","mcp_servers":["b","b"]}}"#,
    );
    assert_eq!(
        resolver.allowed_servers(Some(&key), false).await.unwrap(),
        strings(&["b", "extra"])
    );
}

#[rstest]
#[case::no_permission(false, &["a"], AccessScope::Scoped)]
#[case::required(true, &[], AccessScope::Scoped)]
#[tokio::test]
async fn end_user_requirement(
    #[case] required: bool,
    #[case] expected: &[&str],
    #[case] scope: AccessScope,
) {
    let mut resolver = access();
    resolver.settings.require_end_user_mcp_access_defined = required;
    let key = auth(
        r#"{"end_user_id":"end","object_permission":{"object_permission_id":"key","mcp_servers":["a"]}}"#,
    );
    assert_eq!(
        resolver.server_access(Some(&key), false).await.unwrap(),
        ServerAccess {
            server_ids: strings(expected),
            scope
        }
    );
    assert_eq!(
        resolver
            .reads
            .0
            .lock()
            .unwrap()
            .calls
            .contains(&"caller".to_owned()),
        !required
    );
}

#[tokio::test]
async fn ceilings_run_in_order_and_only_narrow() {
    let resolver = access();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state
            .ceilings
            .insert("end".to_owned(), strings(&["a", "b", "c", "d"]));
        state
            .ceilings
            .insert("agent".to_owned(), strings(&["a", "b", "c"]));
        state.agent_groups = Some(strings(&["a", "b", "c"]));
        state.caller = Some(auth(r#"{"user_id":"caller"}"#));
        state
            .grants
            .insert("caller".to_owned(), strings(&["a", "b"]));
        state
            .ceilings
            .insert("user".to_owned(), strings(&["a", "b"]));
        state.ceilings.insert("org".to_owned(), strings(&["b"]))
    };
    let key = auth(
        r#"{"end_user_id":"end","agent_id":"agent","org_id":"org","object_permission":{"object_permission_id":"key","mcp_servers":["a","b","c","d","e"]}}"#,
    );
    assert_eq!(
        resolver.allowed_servers(Some(&key), false).await.unwrap(),
        strings(&["b"])
    );
    assert_eq!(
        resolver.reads.0.lock().unwrap().calls,
        strings(&["end", "agent", "caller", "user", "user", "org"])
    );
}

#[rstest]
#[case::no_lower(false, &["org"])]
#[case::toolset_restricts(true, &[])]
#[tokio::test]
async fn empty_agent_allows_org_substitution(#[case] toolset: bool, #[case] expected: &[&str]) {
    let resolver = access();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.declared_toolsets = toolset;
        state.ceilings.insert("org".to_owned(), strings(&["org"]))
    };
    let key = auth(r#"{"agent_id":"agent","org_id":"org"}"#);
    let result = resolver.server_access(Some(&key), false).await.unwrap();
    assert_eq!(result.server_ids, strings(expected));
    assert_eq!(result.scope, AccessScope::Scoped);
}

#[rstest]
#[case::undeclared("{}", AccessScope::Unresolved)]
#[case::declared(
    r#"{"object_permission":{"object_permission_id":"key","mcp_servers":[]}}"#,
    AccessScope::Scoped
)]
#[tokio::test]
async fn faults_deny_with_credential_scope(#[case] text: &str, #[case] scope: AccessScope) {
    let resolver = access();
    resolver.reads.0.lock().unwrap().fault = Some("user".to_owned());
    assert_eq!(
        resolver
            .server_access(Some(&auth(text)), false)
            .await
            .unwrap(),
        ServerAccess {
            server_ids: Vec::new(),
            scope
        }
    );
}

#[tokio::test]
async fn absent_auth_and_scope_default_are_unscoped() {
    assert_eq!(AccessScope::default(), AccessScope::Unscoped);
    assert_eq!(
        access().server_access(None, false).await.unwrap(),
        ServerAccess::default()
    );
}

#[rstest]
#[case::key("key")]
#[case::team("team")]
#[case::extras("extras")]
#[case::end("end")]
#[case::agent("agent")]
#[case::caller("caller")]
#[case::user("user")]
#[tokio::test]
async fn each_lower_restriction_prevents_org_substitution(#[case] level: &str) {
    let resolver = access();
    let text = match level {
        "key" => {
            r#"{"org_id":"org","object_permission":{"object_permission_id":"key","mcp_servers":["a"]}}"#
        }
        "team" => r#"{"org_id":"org","team_id":"team"}"#,
        "extras" => r#"{"org_id":"org","access_group_ids":["g"]}"#,
        "end" => r#"{"org_id":"org","end_user_id":"end"}"#,
        "agent" => r#"{"org_id":"org","agent_id":"agent"}"#,
        _ => r#"{"org_id":"org"}"#,
    };
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.ceilings.insert("org".to_owned(), strings(&["org"]));
        match level {
            "team" => {
                state.grants.insert("team".to_owned(), strings(&["a"]));
            }
            "extras" => state.extras = strings(&["a"]),
            "caller" => {
                state.caller = Some(auth("{}"));
                state.grants.insert("caller".to_owned(), strings(&["a"]));
            }
            "end" | "agent" | "user" => {
                state.ceilings.insert(level.to_owned(), strings(&["a"]));
            }
            _ => {}
        }
    }
    let result = resolver
        .server_access(Some(&auth(text)), false)
        .await
        .unwrap();
    assert_eq!(result.scope, AccessScope::Scoped);
    assert!(result.server_ids.is_empty());
}

#[tokio::test]
async fn required_end_user_with_grants_filters_in_order() {
    let mut resolver = access();
    resolver.settings.require_end_user_mcp_access_defined = true;
    resolver
        .reads
        .0
        .lock()
        .unwrap()
        .ceilings
        .insert("end".to_owned(), strings(&["a", "b"]));
    let key = auth(
        r#"{"end_user_id":"end","object_permission":{"object_permission_id":"key","mcp_servers":["b","x","a"]}}"#,
    );
    assert_eq!(
        resolver.allowed_servers(Some(&key), false).await.unwrap(),
        strings(&["b", "a"])
    );
}

#[tokio::test]
async fn unloadable_team_entitlement_is_a_quiet_deny() {
    let resolver = access();
    resolver.reads.0.lock().unwrap().fault = Some("unloadable".to_owned());
    let key = auth(r#"{"team_id":"team"}"#);
    assert_eq!(
        resolver.server_access(Some(&key), false).await.unwrap(),
        ServerAccess {
            server_ids: Vec::new(),
            scope: AccessScope::Unresolved
        }
    );
}
