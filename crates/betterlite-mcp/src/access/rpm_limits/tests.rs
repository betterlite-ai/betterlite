#![cfg(test)]
use crate::access::tests::support::{access, admitted, strings, team};
use betterlite_auth::source_auth::fixtures::admitted_subject;
use std::collections::BTreeMap;

#[tokio::test]
async fn only_the_attributed_team_gets_its_expanded_limits() {
    let resolver = access();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.roster = strings(&["z", "a", "empty", "missing"]);
        let mut first = team("z");
        first.metadata_mcp_rpm_limit = Some(BTreeMap::from([
            ("alias:shared".to_owned(), 9),
            ("unique".to_owned(), 0),
            ("ungranted".to_owned(), 7),
        ]));
        let mut second = team("a");
        second.metadata_mcp_rpm_limit = Some(BTreeMap::from([("alias:shared".to_owned(), 3)]));
        let mut empty = team("empty");
        empty.metadata_mcp_rpm_limit = Some(BTreeMap::new());
        state.teams.insert("z".to_owned(), first);
        state.teams.insert("a".to_owned(), second);
        state.teams.insert("empty".to_owned(), empty);
        state.teams.insert("missing".to_owned(), team("missing"));
        state
            .grants
            .insert("z".to_owned(), strings(&["shared", "unique"]));
        state.grants.insert("a".to_owned(), strings(&["shared"]));
    }
    let limits = resolver
        .admitted_subject_team_rpm_limits(&admitted(false).await)
        .await
        .unwrap();
    assert_eq!(
        limits,
        BTreeMap::from([
            ("z".to_owned(), BTreeMap::from([("unique".to_owned(), 0)])),
            (
                "a".to_owned(),
                BTreeMap::from([("alias:shared".to_owned(), 3)])
            )
        ])
    );
    assert_eq!(
        resolver
            .reads
            .0
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|call| *call == "team:z:false")
            .count(),
        2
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
        1
    );
    resolver.reads.0.lock().unwrap().fault = Some("expand".to_owned());
    assert!(
        resolver
            .admitted_subject_team_rpm_limits(&admitted(false).await)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn own_grants_and_no_applicable_limits_meter_no_team() {
    let resolver = access();
    let key = admitted_subject(serde_json::from_str(r#"{"user_id":"human","object_permission":{"object_permission_id":"own","mcp_servers":["shared"]}}"#).unwrap(), None, false).unwrap();
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.roster = strings(&["team"]);
        let mut row = team("team");
        row.metadata_mcp_rpm_limit = Some(BTreeMap::from([("shared".to_owned(), 5)]));
        state.teams.insert("team".to_owned(), row);
        state.grants.insert("team".to_owned(), strings(&["shared"]));
    }
    assert!(
        resolver
            .admitted_subject_team_rpm_limits(&key)
            .await
            .is_none()
    );
    resolver.reads.0.lock().unwrap().grants.clear();
    assert!(
        resolver
            .admitted_subject_team_rpm_limits(&admitted(false).await)
            .await
            .is_none()
    );
    let pinned = admitted_subject(Default::default(), Some("scope".to_owned()), false).unwrap();
    resolver.reads.0.lock().unwrap().fault = Some("scope".to_owned());
    assert!(
        resolver
            .admitted_subject_team_rpm_limits(&pinned)
            .await
            .is_none()
    );
}
