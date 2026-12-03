#![cfg(test)]

use super::attributing_source;
use crate::access::SourceGrant;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::source_identity;
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn user_wins_and_team_selection_is_lexical() {
    let team = |name: &str| SourceGrant {
        source: UserAPIKeyAuth::construct(AuthInput::Dict(
            serde_json::from_str(&format!(r#"{{"team_id":"{name}"}}"#)).unwrap(),
        ))
        .unwrap(),
        servers: BTreeSet::from(["server".to_owned()]),
    };
    let mut grants = vec![team("z"), team("a")];
    assert_eq!(
        source_identity(&attributing_source(&grants, "server").unwrap().source).team_id,
        Some("a")
    );
    assert!(attributing_source(&grants, "unknown").is_none());
    grants.push(SourceGrant {
        source: UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap(),
        servers: BTreeSet::from(["server".to_owned()]),
    });
    assert!(attributing_source(&grants, "server").is_none());
    assert!(attributing_source(&[], "server").is_none());
}

#[tokio::test]
async fn supplied_grants_skip_reads_but_missing_or_empty_recomputes() {
    use crate::access::tests::support::{access, admitted, strings, team};
    let resolver = access();
    let subject = admitted(false).await;
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.roster = strings(&["team"]);
        state.teams.insert("team".to_owned(), team("team"));
        state.grants.insert("team".to_owned(), strings(&["server"]));
    }
    let computed = resolver
        .admitted_source_grants(&subject, None)
        .await
        .unwrap();
    resolver.reads.0.lock().unwrap().calls.clear();
    let chosen = resolver
        .attributing_source_for_server(&subject, "server", Some(&computed))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source_identity(&chosen).team_id, Some("team"));
    assert!(resolver.reads.0.lock().unwrap().calls.is_empty());
    assert!(
        resolver
            .attributing_source_for_server(&subject, "server", Some(&[]))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        resolver
            .attributing_source_for_server(&subject, "server", None)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        resolver
            .reads
            .0
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|call| call.starts_with("roster:"))
            .count(),
        2
    );
}

#[tokio::test]
async fn billing_preserves_auth_except_attributed_team_and_org() {
    use crate::access::tests::support::{access, admitted, auth, strings, team};
    use betterlite_auth::source_auth::fixtures::admitted_subject;
    let resolver = access();
    let subject = admitted(false).await;
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.roster = strings(&["team"]);
        state.teams.insert("team".to_owned(), team("team"));
        state.grants.insert("team".to_owned(), strings(&["server"]));
    }
    let billed = resolver
        .billing_auth_for_tool_call(&subject, "tool:server")
        .await;
    assert_eq!(source_identity(&billed).team_id, Some("team"));
    assert_eq!(source_identity(&billed).org_id, Some("org-team"));
    assert_eq!(source_identity(&billed).user_id, Some("human"));
    assert_eq!(
        source_identity(
            &resolver
                .billing_auth_for_tool_call(&subject, "unknown")
                .await
        )
        .team_id,
        None
    );
    assert_eq!(
        source_identity(
            &resolver
                .billing_auth_for_tool_call(&subject, "tool:ungranted")
                .await
        )
        .team_id,
        None
    );
    let plain = auth(r#"{"team_id":"original","org_id":"original-org"}"#);
    assert_eq!(
        serde_json::to_string(
            &resolver
                .billing_auth_for_tool_call(&plain, "tool:server")
                .await
        )
        .unwrap(),
        serde_json::to_string(&plain).unwrap()
    );
    let own = admitted_subject(serde_json::from_str(r#"{"user_id":"human","object_permission":{"object_permission_id":"own","mcp_servers":["server"]}}"#).unwrap(), None, false).unwrap();
    assert_eq!(
        source_identity(
            &resolver
                .billing_auth_for_tool_call(&own, "tool:server")
                .await
        )
        .team_id,
        None
    );
    resolver.reads.0.lock().unwrap().fault = Some("tool".to_owned());
    assert_eq!(
        source_identity(
            &resolver
                .billing_auth_for_tool_call(&subject, "tool:server")
                .await
        )
        .team_id,
        None
    );
    resolver.reads.0.lock().unwrap().fault = Some("scope".to_owned());
    let pinned = admitted_subject(BTreeMap::new(), Some("tools".to_owned()), true).unwrap();
    assert_eq!(
        source_identity(
            &resolver
                .billing_auth_for_tool_call(&pinned, "tool:server")
                .await
        )
        .team_id,
        None
    );
}

#[test]
fn equal_team_ids_keep_the_first_source() {
    use crate::access::tests::support::{auth, strings};
    let grants = vec![
        SourceGrant {
            source: auth(r#"{"team_id":"team","org_id":"first"}"#),
            servers: strings(&["server"]).into_iter().collect(),
        },
        SourceGrant {
            source: auth(r#"{"team_id":"team","org_id":"second"}"#),
            servers: strings(&["server"]).into_iter().collect(),
        },
    ];
    assert_eq!(
        source_identity(&attributing_source(&grants, "server").unwrap().source).org_id,
        Some("first")
    );
}
