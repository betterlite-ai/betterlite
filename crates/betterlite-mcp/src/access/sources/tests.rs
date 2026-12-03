#![cfg(test)]
use crate::access::AccessScope;
use crate::access::tests::support::{access, admitted, auth, strings, team};
use betterlite_auth::source_auth::source_identity;
use std::collections::BTreeSet;

#[tokio::test]
async fn sources_follow_roster_order_filter_and_organization() {
    let resolver = access();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.roster = strings(&["z", "bad", "a"]);
        state.teams.insert("z".to_owned(), team("z"));
        state.teams.insert("a".to_owned(), team("a"));
        state.fault = Some("bad".to_owned());
        state
            .grants
            .insert("z".to_owned(), strings(&["z", "shared"]));
        state
            .grants
            .insert("a".to_owned(), strings(&["a", "shared"]));
    }
    let key = admitted(false).await;
    let sources = resolver.admitted_subject_sources(&key, None).await;
    assert_eq!(
        sources
            .iter()
            .map(|source| source_identity(source).team_id)
            .collect::<Vec<_>>(),
        [None, Some("z"), Some("a")]
    );
    assert_eq!(
        source_identity(sources.get(1).unwrap()).org_id,
        Some("org-z")
    );
    let result = resolver.server_access(Some(&key), false).await.unwrap();
    assert_eq!(result.scope, AccessScope::Unscoped);
    assert_eq!(
        result.server_ids.into_iter().collect::<BTreeSet<_>>(),
        strings(&["a", "z", "shared"]).into_iter().collect()
    );
    let filter = BTreeSet::from(["a".to_owned()]);
    let filtered = resolver.admitted_subject_sources(&key, Some(&filter)).await;
    assert_eq!(filtered.len(), 2);
    assert_eq!(source_identity(filtered.get(1).unwrap()).team_id, Some("a"));
    assert_eq!(
        resolver
            .admitted_subject_sources(&key, Some(&BTreeSet::new()))
            .await
            .len(),
        1
    );
}

#[tokio::test]
async fn no_database_or_identity_keeps_only_own_source() {
    let resolver = access();
    resolver.reads.0.lock().unwrap().roster = strings(&["team"]);
    let anonymous = auth("{}");
    assert_eq!(
        resolver
            .admitted_subject_sources(&anonymous, None)
            .await
            .len(),
        1
    );
    resolver.reads.0.lock().unwrap().database = false;
    assert_eq!(
        resolver
            .admitted_subject_sources(&admitted(false).await, None)
            .await
            .len(),
        1
    );
    assert!(resolver.reads.0.lock().unwrap().calls.is_empty());
}

#[tokio::test]
async fn own_grants_are_not_copied_to_team_sources() {
    let mut resolver = access();
    resolver.settings.require_key_mcp_access_defined = true;
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.roster = strings(&["team"]);
        state.teams.insert("team".to_owned(), team("team"));
        state
            .grants
            .insert("team".to_owned(), strings(&["team-server"]));
    }
    let key = auth(
        r#"{"user_id":"human","object_permission":{"object_permission_id":"own","mcp_servers":["own-server"]}}"#,
    );
    let grants = resolver.admitted_source_grants(&key, None).await.unwrap();
    assert_eq!(
        grants.first().unwrap().servers,
        BTreeSet::from(["own-server".to_owned()])
    );
    assert_eq!(
        grants.get(1).unwrap().servers,
        BTreeSet::from(["team-server".to_owned()])
    );
    assert!(resolver.toolset_scope(&key).await.unwrap().is_none());
}

#[tokio::test]
async fn pinned_toolset_intersects_every_source_and_faults_deny() {
    use betterlite_auth::source_auth::fixtures::admitted_subject;
    let resolver = access();
    let key = admitted_subject(serde_json::from_str(r#"{"user_id":"human","object_permission":{"object_permission_id":"own","mcp_servers":["own","shared"]}}"#).unwrap(), Some("tools".to_owned()), true).unwrap();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.roster = strings(&["team"]);
        state.teams.insert("team".to_owned(), team("team"));
        state
            .grants
            .insert("team".to_owned(), strings(&["team", "shared"]));
        state.scope.insert("shared".to_owned(), strings(&["tool"]));
    }
    let grants = resolver.admitted_source_grants(&key, None).await.unwrap();
    assert_eq!(grants.len(), 2);
    assert_eq!(
        grants.first().unwrap().servers,
        BTreeSet::from(["shared".to_owned()])
    );
    assert_eq!(
        grants.get(1).unwrap().servers,
        BTreeSet::from(["shared".to_owned()])
    );
    assert!(
        resolver
            .reads
            .0
            .lock()
            .unwrap()
            .calls
            .contains(&"scope:[\"tools\"]:true".to_owned())
    );
    resolver.reads.0.lock().unwrap().scope.clear();
    assert!(
        resolver
            .resolve_admitted_subject_servers(&key, None)
            .await
            .unwrap()
            .is_empty()
    );
    resolver.reads.0.lock().unwrap().fault = Some("scope".to_owned());
    resolver
        .admitted_source_grants(&key, None)
        .await
        .unwrap_err();
    let denied = resolver.server_access(Some(&key), false).await.unwrap();
    assert!(denied.server_ids.is_empty());
    assert_eq!(denied.scope, AccessScope::Scoped);
    let unscoped = admitted_subject(Default::default(), Some("tools".to_owned()), false).unwrap();
    assert_eq!(
        resolver
            .server_access(Some(&unscoped), false)
            .await
            .unwrap()
            .scope,
        AccessScope::Unresolved
    );
}

#[tokio::test]
async fn own_opt_out_does_not_remove_team_grants() {
    use betterlite_auth::source_auth::fixtures::admitted_subject;
    let mut resolver = access();
    resolver.settings.require_key_mcp_access_defined = true;
    let key = admitted_subject(serde_json::from_str(r#"{"user_id":"human","object_permission":{"object_permission_id":"own","mcp_servers":["no-mcp-servers"]}}"#).unwrap(), None, false).unwrap();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.roster = strings(&["team"]);
        let mut row = team("team");
        row.organization_id = None;
        state.teams.insert("team".to_owned(), row);
        state
            .grants
            .insert("team".to_owned(), strings(&["team-server"]));
    }
    let result = resolver.server_access(Some(&key), false).await.unwrap();
    assert_eq!(result.scope, AccessScope::Unscoped);
    assert_eq!(result.server_ids, strings(&["team-server"]));
}

#[tokio::test]
async fn roster_lookup_failure_preserves_own_grants() {
    let resolver = access();
    resolver.reads.0.lock().unwrap().fault = Some("roster".to_owned());
    let subject = auth(
        r#"{"user_id":"human","object_permission":{"object_permission_id":"own","mcp_servers":["own-server"]}}"#,
    );
    assert_eq!(
        resolver
            .resolve_admitted_subject_servers(&subject, None)
            .await
            .unwrap(),
        strings(&["own-server"])
    );
    assert!(
        resolver
            .reads
            .0
            .lock()
            .unwrap()
            .calls
            .contains(&"roster:human:false".to_owned())
    );
}
