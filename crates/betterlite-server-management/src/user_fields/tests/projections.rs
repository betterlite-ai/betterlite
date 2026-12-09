use std::sync::{Arc, Mutex};

use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use super::support::{RecordingLookupCache, ScriptedOrgUsers, ScriptedTeams, live_lookup, user};
use crate::user_fields::projections::{
    LiveOrgUserLookup, TeamIdsError, fetch_user_team_ids, get_team_from_list, holds_org_admin,
    is_org_admin,
};

fn team_list(source: &str) -> Vec<LiteLLMTeamTable> {
    serde_json::from_str(source).unwrap()
}

fn membership_user(role: &str) -> LiteLLMUserTable {
    user(&format!(
        r#"{{"user_id":"user-1","organization_memberships":[{{"user_id":"user-1","organization_id":"org-1","user_role":"{role}","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}}]}}"#
    ))
}

#[tokio::test]
async fn fetch_teams_missing() {
    let missing = ScriptedTeams {
        teams: None,
        failure: false,
    };
    assert!(
        fetch_user_team_ids(&missing, "user-1")
            .await
            .unwrap()
            .is_empty()
    );

    let present = ScriptedTeams {
        teams: Some(vec!["team-1".to_owned(), "team-2".to_owned()]),
        failure: false,
    };
    assert_eq!(
        fetch_user_team_ids(&present, "user-1").await.unwrap(),
        vec!["team-1".to_owned(), "team-2".to_owned()]
    );

    let failing = ScriptedTeams {
        teams: None,
        failure: true,
    };
    let failure = fetch_user_team_ids(&failing, "user-1").await.unwrap_err();
    assert!(matches!(failure, TeamIdsError::Session(_)));
}

#[test]
fn first_team_match() {
    let teams = team_list(
        r#"[{"team_id":"team-2","team_alias":"first"},{"team_id":"team-1","team_alias":"other"},{"team_id":"team-2","team_alias":"second"}]"#,
    );
    assert_eq!(
        get_team_from_list(Some(&teams), "team-2").map(|team| team
            .fields
            .base
            .team_alias
            .as_deref()),
        Some(Some("first"))
    );
    assert!(get_team_from_list(Some(&teams), "team-3").is_none());
    assert!(get_team_from_list(None, "team-1").is_none());
}

#[test]
fn org_admin_exact_membership() {
    let admin = membership_user("org_admin");
    assert!(holds_org_admin(Some(&admin), "org-1"));
    assert!(!holds_org_admin(Some(&admin), "org-2"));
    assert!(!holds_org_admin(None, "org-1"));

    let uppercase = membership_user("ORG_ADMIN");
    assert!(!holds_org_admin(Some(&uppercase), "org-1"));

    let without_memberships = user(r#"{"user_id":"user-1"}"#);
    assert!(!holds_org_admin(Some(&without_memberships), "org-1"));
}

// the production adapter forwards the user id into get_user_object's cache tier and, with no store, reports NoDatabase
#[tokio::test]
async fn live_lookup_without_a_store_errors() {
    let cache = Arc::new(RecordingLookupCache {
        reads: Mutex::new(Vec::new()),
    });
    let lookup = live_lookup(&cache);
    let failure = is_org_admin(&LiveOrgUserLookup { lookup: &lookup }, "user-1", "org-1")
        .await
        .unwrap_err();
    assert!(matches!(failure, UserLookupError::NoDatabase));
    let reads = cache.reads.lock().unwrap();
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0], "user-1");
}

#[tokio::test]
async fn org_lookup_no_upsert() {
    let lookup = ScriptedOrgUsers {
        user: Some(membership_user("org_admin")),
        failure: false,
        requests: Mutex::new(Vec::new()),
    };
    let admin = is_org_admin(&lookup, "user-1", "org-1").await.unwrap();

    let viewer = ScriptedOrgUsers {
        user: Some(membership_user("internal_user")),
        failure: false,
        requests: Mutex::new(Vec::new()),
    };
    let viewer_is_admin = is_org_admin(&viewer, "user-1", "org-1").await.unwrap();

    let failing = ScriptedOrgUsers {
        user: None,
        failure: true,
        requests: Mutex::new(Vec::new()),
    };
    let failure = is_org_admin(&failing, "user-1", "org-1").await.unwrap_err();

    assert!(admin);
    assert_eq!(
        lookup.requests.lock().unwrap().as_slice(),
        &[("user-1".to_owned(), false)]
    );
    assert!(!viewer_is_admin);
    assert!(matches!(failure, UserLookupError::NoDatabase));
    assert_eq!(
        failing.requests.lock().unwrap().as_slice(),
        &[("user-1".to_owned(), false)]
    );
}
