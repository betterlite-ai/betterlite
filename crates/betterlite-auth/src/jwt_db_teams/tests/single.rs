use std::sync::Arc;

use super::support::{Memberships, Script, lookup, membership_lookup, rendered, team};

use crate::jwt_db_teams::ResolvedTeam;
use crate::jwt_db_teams::single::resolve_single_team_fallback;

const TEAM_A: &str = r#"{"team_id": "team-a", "models": ["model-a"]}"#;
const UNDECODABLE: &str = r#"{"team_id": 5}"#;

fn one_team() -> Vec<String> {
    vec!["team-a".to_owned()]
}

#[tokio::test]
async fn single_team_zero_one_many() {
    let script = Arc::new(Script::new().with_team(TEAM_A));
    let lookup = lookup(&script, true);
    let members = Memberships::new();
    members.member("user-1", "team-a");
    let memberships = membership_lookup(&members, true);

    let none: Vec<String> = Vec::new();
    let zero_teams =
        resolve_single_team_fallback(&none, Some("user-1"), None, &lookup, &memberships)
            .await
            .expect("zero teams is not an error");
    assert_eq!(zero_teams, ResolvedTeam::default());

    let single_team =
        resolve_single_team_fallback(&one_team(), Some("user-1"), None, &lookup, &memberships)
            .await
            .expect("the single team loads");
    assert_eq!(single_team.team_id.as_deref(), Some("team-a"));
    assert_eq!(single_team.team, Some(team(TEAM_A)));
    assert_eq!(
        single_team
            .membership
            .expect("the member row loads")
            .user_id,
        "user-1"
    );

    let many = vec!["team-a".to_owned(), "team-b".to_owned()];
    let several_teams =
        resolve_single_team_fallback(&many, Some("user-1"), None, &lookup, &memberships)
            .await
            .expect("many teams is not an error");
    assert_eq!(several_teams, ResolvedTeam::default());
    assert_eq!(
        members.calls(),
        vec![("user-1".to_owned(), "team-a".to_owned())],
        "only the one-team case reads a membership"
    );
}

#[tokio::test]
async fn single_team_http_debug_skip() {
    let script = Arc::new(Script::new().with_raw("team-a", UNDECODABLE));
    let lookup = lookup(&script, true);
    let members = Memberships::new();
    let memberships = membership_lookup(&members, true);
    let resolved =
        resolve_single_team_fallback(&one_team(), Some("user-1"), None, &lookup, &memberships)
            .await
            .expect("an HTTPException is swallowed");
    assert_eq!(resolved, ResolvedTeam::default());
    assert_eq!(script.events(), vec!["team team-a"]);
    assert!(members.calls().is_empty());
}

#[tokio::test]
async fn single_team_none_row() {
    let script = Arc::new(Script::new());
    let lookup = lookup(&script, true);
    let members = Memberships::new();
    let memberships = membership_lookup(&members, true);
    // betterlite raises TeamNotFound where LiteLLM returned a None row; both answer the empty tuple
    let resolved =
        resolve_single_team_fallback(&one_team(), Some("user-1"), None, &lookup, &memberships)
            .await
            .expect("an absent row is not an error");
    assert_eq!(resolved, ResolvedTeam::default());
    assert_eq!(script.events(), vec!["team team-a"]);
    assert!(members.calls().is_empty());
}

#[tokio::test]
async fn single_team_other_error_propagates() {
    let script = Arc::new(Script::new().with_team(TEAM_A));
    let lookup = lookup(&script, false);
    let members = Memberships::new();
    let memberships = membership_lookup(&members, true);
    let error =
        resolve_single_team_fallback(&one_team(), Some("user-1"), None, &lookup, &memberships)
            .await
            .expect_err("a plain lookup failure escapes");
    let (status, error_type, message) = rendered(error);
    assert_eq!(status, 401);
    assert_eq!(error_type, "auth_error");
    assert_eq!(
        message,
        "Authentication Error, No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
    assert!(members.calls().is_empty());
}

#[tokio::test]
async fn falsey_user_skips_membership() {
    let script = Arc::new(Script::new().with_team(TEAM_A));
    let lookup = lookup(&script, true);
    let members = Memberships::new();
    members.member("user-1", "team-a");
    let memberships = membership_lookup(&members, true);

    let no_user = resolve_single_team_fallback(&one_team(), None, None, &lookup, &memberships)
        .await
        .expect("a missing user id still resolves the team");
    assert_eq!(no_user.team_id.as_deref(), Some("team-a"));
    assert_eq!(no_user.membership, None);

    let empty_user =
        resolve_single_team_fallback(&one_team(), Some(""), None, &lookup, &memberships)
            .await
            .expect("an empty user id still resolves the team");
    assert_eq!(empty_user.team_id.as_deref(), Some("team-a"));
    assert_eq!(empty_user.membership, None);
    assert!(members.calls().is_empty());

    let resolved =
        resolve_single_team_fallback(&one_team(), Some("user-1"), None, &lookup, &memberships)
            .await
            .expect("the member row loads");
    assert_eq!(
        resolved
            .membership
            .expect("the member row is present")
            .team_id,
        "team-a"
    );
    assert_eq!(
        members.calls(),
        vec![("user-1".to_owned(), "team-a".to_owned())]
    );
}

#[tokio::test]
async fn membership_error_never_drops_limits() {
    let script = Arc::new(Script::new().with_team(TEAM_A));
    let lookup = lookup(&script, true);
    let members = Memberships::new();
    members.fail_as_outage();
    let memberships = membership_lookup(&members, true);
    let outage_error =
        resolve_single_team_fallback(&one_team(), Some("user-1"), None, &lookup, &memberships)
            .await
            .expect_err("a membership outage escapes instead of dropping the limits");
    let (status, error_type, _message) = rendered(outage_error);
    assert_eq!(status, 503);
    assert_eq!(error_type, "no_db_connection");

    let no_rows = membership_lookup(&members, false);
    let plain_error =
        resolve_single_team_fallback(&one_team(), Some("user-1"), None, &lookup, &no_rows)
            .await
            .expect_err("a database-less membership read escapes");
    let (plain_status, plain_error_type, message) = rendered(plain_error);
    assert_eq!(plain_status, 401);
    assert_eq!(plain_error_type, "auth_error");
    assert!(
        message.contains("Authentication Error"),
        "the plain failure keeps the auth shape: {message}"
    );
}
