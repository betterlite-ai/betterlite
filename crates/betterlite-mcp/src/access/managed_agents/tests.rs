#![cfg(test)]
use crate::access::tests::support::{access, auth, strings, team};
use crate::access::{AccessError, AccessScope};
use betterlite_auth::identity::FailureCode;
use betterlite_auth::managed_admission::managed_token;
use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::{ManagedPolicy, fixtures::admitted_subject, source_identity};
use rstest::rstest;

fn managed(context: &str, team_id: Option<&str>) -> UserAPIKeyAuth {
    let fields = serde_json::from_str(&format!(
        r#"{{"agent_id":"agent","team_id":{}}}"#,
        serde_json::to_string(&team_id).unwrap()
    ))
    .unwrap();
    let mut key = managed_token(fields, serde_json::from_str(context).unwrap()).unwrap();
    let policy =
        serde_json::from_str(r#"{"agent_id":"agent","agent_name":"Agent","agent_card_params":{}}"#)
            .unwrap();
    key.attach_server_only_fields(ServerOnlyFields {
        managed_agent_policy: Some(policy),
        invoked_agent_id: None,
        invoked_agent_policy: None,
        source_team_rpm_limits: None,
    });
    key
}

#[rstest]
#[case::absent("null")]
#[case::autonomous(r#"{"agent_id":"agent","mode":"autonomous"}"#)]
#[tokio::test]
async fn autonomous_intersects_every_ceiling_and_caller(#[case] context: &str) {
    let resolver = access();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state
            .ceilings
            .insert("agent".to_owned(), strings(&["z", "b", "a", "c", "a"]));
        state.managed_ceilings = vec![strings(&["alias:c", "a", "b"]), strings(&["a", "b"])];
        state.caller = Some(auth("{}"));
        state.grants.insert("caller".to_owned(), strings(&["b"]))
    };
    let key = managed(context, None);
    assert_eq!(
        source_identity(&key).has_managed_agent_policy,
        ManagedPolicy::Present
    );
    let result = resolver.server_access(Some(&key), false).await.unwrap();
    assert_eq!(result.scope, AccessScope::Scoped);
    assert_eq!(result.server_ids, strings(&["b"]));
    resolver.reads.0.lock().unwrap().managed_ceilings.clear();
    resolver.reads.0.lock().unwrap().caller = None;
    assert_eq!(
        resolver.managed_agent_servers(&key).await.unwrap(),
        strings(&["a", "b", "c", "z"])
    );
    assert!(
        resolver
            .managed_agent_servers(&auth("{}"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[rstest]
#[case::own_only(None, &["own"])]
#[case::one_team(Some("team"), &["own","team-server"])]
#[tokio::test]
async fn delegated_intersects_human_and_only_agent_team(
    #[case] team_id: Option<&str>,
    #[case] expected: &[&str],
) {
    let resolver = access();
    let human = admitted_subject(serde_json::from_str(r#"{"user_id":"human","object_permission":{"object_permission_id":"own","mcp_servers":["own"]}}"#).unwrap(), None, true).unwrap();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.human = Some(human);
        state.ceilings.insert(
            "agent".to_owned(),
            strings(&["own", "team-server", "other-server", "agent-only"]),
        );
        state.roster = strings(&["team", "other"]);
        state.teams.insert("team".to_owned(), team("team"));
        state.teams.insert("other".to_owned(), team("other"));
        state
            .grants
            .insert("team".to_owned(), strings(&["team-server"]));
        state
            .grants
            .insert("other".to_owned(), strings(&["other-server"]))
    };
    let key = managed(
        r#"{"agent_id":"agent","mode":"delegated","user_id":"human"}"#,
        team_id,
    );
    assert_eq!(
        resolver.managed_agent_servers(&key).await.unwrap(),
        strings(expected)
    );
    assert!(
        resolver
            .reads
            .0
            .lock()
            .unwrap()
            .calls
            .contains(&"human:human:true".to_owned())
    );
    let subject = resolver.delegated_resource_subject("human").await.unwrap();
    assert!(source_identity(&subject).mcp_explicit_grants_only);
    assert!(source_identity(&subject).requires_fresh_policy);
}

#[tokio::test]
async fn delegated_without_human_has_no_servers() {
    let resolver = access();
    resolver
        .reads
        .0
        .lock()
        .unwrap()
        .ceilings
        .insert("agent".to_owned(), strings(&["a"]));
    let key = managed(r#"{"agent_id":"agent","mode":"delegated"}"#, None);
    assert!(
        resolver
            .managed_agent_servers(&key)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !resolver
            .reads
            .0
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|call| call.starts_with("human:"))
    );
}

#[rstest]
#[case::agent("agent")]
#[case::managed("managed")]
#[case::expansion("expand")]
#[case::caller("caller")]
#[case::reload("reload")]
#[tokio::test]
async fn every_fault_becomes_policy_unavailable(#[case] fault: &str) {
    let resolver = access();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.fault = Some(fault.to_owned());
        state.managed_ceilings = vec![strings(&["a"])];
    };
    let key = managed(
        r#"{"agent_id":"agent","mode":"delegated","user_id":"human"}"#,
        None,
    );
    let error = resolver.server_access(Some(&key), false).await.unwrap_err();
    let AccessError::Identity(failure) = error else {
        panic!("expected an identity failure");
    };
    assert_eq!(failure.code, FailureCode::PolicyUnavailable);
    assert_eq!(failure.message, "Agent MCP policy is unavailable");
}
