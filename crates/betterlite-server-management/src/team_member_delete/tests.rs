#![cfg(test)]

mod audit_adapters;
mod postgres;
mod support;

use std::sync::atomic::Ordering::Relaxed;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};

use super::error::{FailureStatus, MemberDeleteError, MemberDeleteRejection};
use super::postgres::{decode_token_row, fill_prisma_team_lists};
use super::projection::cleanup_members_with_roles;
use super::request::MemberDeleteInput;
use super::service::TeamMemberDeleteResult;
use support::assert_step_order;

async fn delete(
    fixture: &support::Fixture,
    input: &MemberDeleteInput,
    auth: &UserAPIKeyAuth,
) -> Result<TeamMemberDeleteResult, MemberDeleteError> {
    fixture.delete(input, auth).await
}

fn rejection(error: &MemberDeleteError) -> &MemberDeleteRejection {
    let MemberDeleteError::Rejection(rejection) = error else {
        panic!("expected a rejection, got {error:?}");
    };
    rejection
}

#[tokio::test]
async fn no_database_500() {
    let fixture = support::fixture();
    let error = fixture
        .service(None)
        .delete_member(
            &support::input(Some("team-1"), Some("u1"), None),
            &support::proxy_admin(),
        )
        .await
        .unwrap_err();
    let rejection = rejection(&error);
    assert_eq!(rejection.status(), FailureStatus::Internal);
    assert_eq!(rejection.to_string(), "No db connected");
}

#[tokio::test]
async fn missing_team_id_400() {
    let fixture = support::fixture();
    let error = delete(
        &fixture,
        &support::input(None, Some("u1"), None),
        &support::proxy_admin(),
    )
    .await
    .unwrap_err();
    let rejection = rejection(&error);
    assert_eq!(rejection.status(), FailureStatus::BadRequest);
    assert_eq!(rejection.to_string(), "No team id passed in");
}

#[tokio::test]
async fn missing_member_identity_400() {
    let fixture = support::fixture();
    let error = delete(
        &fixture,
        &support::input(Some("team-1"), None, None),
        &support::proxy_admin(),
    )
    .await
    .unwrap_err();
    let rejection = rejection(&error);
    assert_eq!(rejection.status(), FailureStatus::BadRequest);
    assert_eq!(
        rejection.to_string(),
        "Either user_id or user_email needs to be passed in"
    );
}

#[tokio::test]
async fn unknown_team_400() {
    let fixture = support::fixture();
    let error = delete(
        &fixture,
        &support::input(Some("team-missing"), Some("u1"), None),
        &support::proxy_admin(),
    )
    .await
    .unwrap_err();
    let rejection = rejection(&error);
    assert_eq!(rejection.status(), FailureStatus::BadRequest);
    assert_eq!(
        rejection.to_string(),
        "Team id=team-missing does not exist in db"
    );
}

#[tokio::test]
async fn scoped_admin_allowed() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[support::admin("u1"), support::member(Some("u2"), None)],
    ));
    let result = delete(
        &fixture,
        &support::input(Some("team-1"), Some("u2"), None),
        &support::team_admin("u1", "team-1"),
    )
    .await
    .unwrap();
    assert_eq!(result.after_members, vec![support::admin("u1")]);
    assert_eq!(fixture.roster("team-1"), vec![support::admin("u1")]);
}

#[tokio::test]
async fn unrelated_user_403() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[support::member(Some("u2"), None)],
    ));
    let error = delete(
        &fixture,
        &support::input(Some("team-1"), Some("u2"), None),
        &support::member_auth("u1"),
    )
    .await
    .unwrap_err();
    let rejection = rejection(&error);
    assert_eq!(rejection.status(), FailureStatus::Forbidden);
    assert_eq!(
        rejection.to_string(),
        "Call not allowed. User not proxy admin OR team admin. route=/team/member_delete, team_id=team-1"
    );
    assert_eq!(
        fixture.roster("team-1"),
        vec![support::member(Some("u2"), None)]
    );
}

#[tokio::test]
async fn remove_by_email() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[
            support::member(None, Some("row@example.com")),
            support::member(Some("u2"), None),
        ],
    ));
    fixture.add_user(support::user("u1", Some("row@example.com"), &["team-1"]));
    fixture.add_membership("team-1", "u1");
    let result = delete(
        &fixture,
        &support::input(Some("team-1"), None, Some("row@example.com")),
        &support::proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.after_members,
        vec![support::member(Some("u2"), None)]
    );
    assert_eq!(
        fixture.roster("team-1"),
        vec![support::member(Some("u2"), None)]
    );
    assert!(fixture.user_teams("u1").is_empty());
    assert!(!fixture.has_membership("team-1", "u1"));
    assert_eq!(result.before_members.len(), 2);
    assert!(
        fixture
            .log
            .events()
            .iter()
            .any(|event| event == "users-by-email:row@example.com")
    );
}

#[tokio::test]
async fn id_or_email_matches() {
    let by_id = support::member(Some("u1"), None);
    let by_email = support::member(None, Some("b@example.com"));
    let neither = support::member(Some("u3"), None);
    let anonymous = support::member(None, Some("other@example.com"));
    let members = [
        by_id.clone(),
        by_email.clone(),
        neither.clone(),
        anonymous.clone(),
    ];
    let both = support::input(Some("team-1"), Some("u1"), Some("b@example.com")).address();
    let cleanup = cleanup_members_with_roles(&members, &both);
    assert_eq!(cleanup.removed, vec![by_id.clone(), by_email.clone()]);
    assert_eq!(cleanup.kept, vec![neither.clone(), anonymous.clone()]);
    let id_only = support::input(Some("team-1"), Some("u1"), None).address();
    let id_only_cleanup = cleanup_members_with_roles(&members, &id_only);
    assert_eq!(id_only_cleanup.removed, vec![by_id.clone()]);
    assert_eq!(
        id_only_cleanup.kept,
        vec![by_email.clone(), neither.clone(), anonymous.clone()]
    );
    let email_only = support::input(Some("team-1"), None, Some("b@example.com")).address();
    let email_only_cleanup = cleanup_members_with_roles(&members, &email_only);
    assert_eq!(email_only_cleanup.removed, vec![by_email]);
    assert_eq!(email_only_cleanup.kept, vec![by_id, neither, anonymous]);
}

#[tokio::test]
async fn stale_user_team_cleanup() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[support::member(Some("u2"), None)],
    ));
    fixture.add_user(support::user("u1", None, &["team-1", "other"]));
    fixture.add_membership("team-1", "u1");
    let result = delete(
        &fixture,
        &support::input(Some("team-1"), Some("u1"), None),
        &support::proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.after_members,
        vec![support::member(Some("u2"), None)]
    );
    assert_eq!(fixture.user_teams("u1"), support::lines(&["other"]));
    assert!(!fixture.has_membership("team-1", "u1"));
    assert!(
        fixture
            .log
            .events()
            .iter()
            .all(|event| !event.starts_with("write-roster") && !event.starts_with("archive"))
    );
}

#[tokio::test]
async fn duplicate_email_only_stale_users() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[support::member(Some("u3"), None)],
    ));
    fixture.add_user(support::user("u1", Some("dup@example.com"), &["team-1"]));
    fixture.add_user(support::user("u2", Some("dup@example.com"), &["other"]));
    fixture.add_membership("team-1", "u1");
    fixture.add_membership("team-1", "u2");
    fixture.add_key(support::key("k1", "team-1", "u1"));
    fixture.add_key(support::key("k2", "team-1", "u2"));
    let result = delete(
        &fixture,
        &support::input(Some("team-1"), None, Some("dup@example.com")),
        &support::proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.after_members,
        vec![support::member(Some("u3"), None)]
    );
    assert!(fixture.user_teams("u1").is_empty());
    assert_eq!(fixture.user_teams("u2"), support::lines(&["other"]));
    assert!(!fixture.has_membership("team-1", "u1"));
    assert!(fixture.has_membership("team-1", "u2"));
    assert_eq!(fixture.tokens(), support::lines(&["k2"]));
    let events = fixture.log.events();
    assert!(events.iter().any(|event| event == "delete-keys:u1"));
    assert!(events.iter().all(|event| event != "delete-keys:u1,u2"));
    assert!(
        events
            .iter()
            .all(|event| !event.starts_with("write-roster"))
    );
}

#[tokio::test]
async fn user_absent_400() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[support::member(Some("u2"), None)],
    ));
    let error = delete(
        &fixture,
        &support::input(Some("team-1"), None, Some("missing@example.com")),
        &support::proxy_admin(),
    )
    .await
    .unwrap_err();
    let rejection = rejection(&error);
    assert_eq!(rejection.status(), FailureStatus::BadRequest);
    assert_eq!(rejection.to_string(), "User not found in team");
    assert!(
        fixture
            .log
            .events()
            .iter()
            .all(|event| !event.starts_with("write-roster")
                && !event.starts_with("delete-membership")
                && !event.starts_with("delete-keys"))
    );
}

fn fixture_with_team_keys() -> support::Fixture {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[
            support::member(Some("u1"), None),
            support::member(Some("u2"), None),
        ],
    ));
    fixture.add_user(support::user("u1", None, &["team-1"]));
    fixture.add_membership("team-1", "u1");
    fixture.add_key(support::key("k1", "team-1", "u1"));
    fixture.add_key(support::key("k2", "team-1", "u1"));
    fixture.add_key(support::key("k3", "team-1", "u2"));
    fixture.add_key(support::key("k4", "team-2", "u1"));
    fixture.jwt.add_mapping("k1", "sub", "claim-k1", "iss");
    fixture
}

#[tokio::test]
async fn remove_associated_keys() {
    let fixture = fixture_with_team_keys();
    let result = delete(
        &fixture,
        &support::input(Some("team-1"), Some("u1"), None),
        &support::proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.after_members,
        vec![support::member(Some("u2"), None)]
    );
    assert_eq!(fixture.tokens(), support::lines(&["k3", "k4"]));
    let events = fixture.log.events();
    assert!(events.iter().any(|event| event == "archive:k1,k2"));
    assert!(events.iter().any(|event| event == "delete-keys:u1"));
    assert!(events.iter().any(|event| event == "audit:k1:admin"));
    assert!(events.iter().any(|event| event == "audit:k2:admin"));
    assert!(
        events
            .iter()
            .any(|event| event == "mapping:jwt_key_mapping:iss:sub:claim-k1")
    );
    assert_step_order(
        &events,
        &["archive:k1,k2", "delete-keys:u1", "audit:k1:admin"],
    );
}

#[tokio::test]
async fn roster_race() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[
            support::member(Some("u1"), None),
            support::member(Some("u2"), None),
        ],
    ));
    fixture.set_locked_roster("team-1", Some(vec![support::member(Some("u2"), None)]));
    fixture.add_user(support::user("u1", None, &["team-1"]));
    fixture.add_membership("team-1", "u1");
    let result = delete(
        &fixture,
        &support::input(Some("team-1"), Some("u1"), None),
        &support::proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.after_members,
        vec![support::member(Some("u2"), None)]
    );
    assert!(fixture.user_teams("u1").is_empty());
    assert!(!fixture.has_membership("team-1", "u1"));
    assert!(
        fixture
            .log
            .events()
            .iter()
            .all(|event| !event.starts_with("write-roster"))
    );
}

#[tokio::test]
async fn team_disappears_under_lock() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[support::member(Some("u1"), None)],
    ));
    fixture.set_locked_roster("team-1", None);
    let error = delete(
        &fixture,
        &support::input(Some("team-1"), Some("u1"), None),
        &support::proxy_admin(),
    )
    .await
    .unwrap_err();
    let rejection = rejection(&error);
    assert_eq!(rejection.to_string(), "Team id=team-1 does not exist in db");
    assert_eq!(
        fixture.roster("team-1"),
        vec![support::member(Some("u1"), None)]
    );
}

#[tokio::test]
async fn sorted_membership_deletes() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[
            support::member(Some("u2"), Some("dup@example.com")),
            support::member(Some("u1"), Some("dup@example.com")),
        ],
    ));
    fixture.add_membership("team-1", "u1");
    fixture.add_membership("team-1", "u2");
    let result = delete(
        &fixture,
        &support::input(Some("team-1"), None, Some("dup@example.com")),
        &support::proxy_admin(),
    )
    .await
    .unwrap();
    assert!(result.after_members.is_empty());
    let events = fixture.log.events();
    assert_step_order(&events, &["delete-membership:u1", "delete-membership:u2"]);
    assert!(!fixture.has_membership("team-1", "u1"));
    assert!(!fixture.has_membership("team-1", "u2"));
}

#[tokio::test]
async fn archive_before_delete_same_tx() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[support::member(Some("u1"), None)],
    ));
    fixture.add_user(support::user("u1", None, &["team-1"]));
    fixture.add_membership("team-1", "u1");
    fixture.add_key(support::key("k1", "team-1", "u1"));
    delete(
        &fixture,
        &support::input(Some("team-1"), Some("u1"), None),
        &support::proxy_admin(),
    )
    .await
    .unwrap();
    let events = fixture.log.events();
    assert_step_order(
        &events,
        &[
            "lock:team-1",
            "roster:team-1",
            "users:u1",
            "tokens:u1",
            "write-roster:team-1:0",
            "delete-membership:u1",
            "archive:k1",
            "delete-keys:u1",
        ],
    );
    assert!(events.iter().all(|event| !event.starts_with("rollback")));
}

#[tokio::test]
async fn rollback() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[
            support::member(Some("u1"), None),
            support::member(Some("u2"), None),
        ],
    ));
    fixture.add_user(support::user("u1", None, &["team-1"]));
    fixture.add_membership("team-1", "u1");
    fixture.add_key(support::key("k1", "team-1", "u1"));
    fixture.set_fail_archive();
    let error = delete(
        &fixture,
        &support::input(Some("team-1"), Some("u1"), None),
        &support::proxy_admin(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, MemberDeleteError::MissingRow));
    assert_eq!(
        fixture.roster("team-1"),
        vec![
            support::member(Some("u1"), None),
            support::member(Some("u2"), None)
        ]
    );
    assert_eq!(fixture.user_teams("u1"), support::lines(&["team-1"]));
    assert!(fixture.has_membership("team-1", "u1"));
    assert_eq!(fixture.tokens(), support::lines(&["k1"]));
}

#[tokio::test]
async fn postcommit_effect_order() {
    let fixture = support::fixture();
    fixture.add_team(support::team_with_alias(
        "team-1",
        "Alias One",
        &[support::member(Some("u1"), None)],
    ));
    fixture.add_user(support::user("u1", None, &["team-1"]));
    fixture.add_membership("team-1", "u1");
    fixture.add_key(support::key("k1", "team-1", "u1"));
    fixture.jwt.add_mapping("k1", "sub", "claim-k1", "iss");
    delete(
        &fixture,
        &support::input(Some("team-1"), Some("u1"), None),
        &support::proxy_admin(),
    )
    .await
    .unwrap();
    let events = fixture.log.events();
    assert_step_order(
        &events,
        &[
            "audit:k1:admin",
            "key-cache:team_id:team-1",
            "publish:team_id:team-1",
            "key-cache:team_alias:Alias One",
            "publish:team_alias:Alias One",
            "key-cache:k1",
            "publish:k1",
            "mapping:jwt_key_mapping:iss:sub:claim-k1",
            "mapping:u1",
            "mapping:team-1_u1",
            "mapping:team_membership:u1:team-1",
            "metric:team=team-1,team_alias=Alias One:0",
            "membership-audit:team-1:1->0",
        ],
    );
}

#[tokio::test]
async fn postcommit_failure_keeps_rows() {
    let fixture = support::fixture();
    fixture.add_team(support::team(
        "team-1",
        &[support::member(Some("u1"), None)],
    ));
    fixture.add_user(support::user("u1", None, &["team-1"]));
    fixture.add_membership("team-1", "u1");
    fixture.add_key(support::key("k1", "team-1", "u1"));
    fixture.audit.failing.store(true, Relaxed);
    let error = delete(
        &fixture,
        &support::input(Some("team-1"), Some("u1"), None),
        &support::proxy_admin(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, MemberDeleteError::MissingRow));
    assert!(fixture.roster("team-1").is_empty());
    assert!(fixture.user_teams("u1").is_empty());
    assert!(!fixture.has_membership("team-1", "u1"));
    assert!(fixture.tokens().is_empty());
    let events = fixture.log.events();
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("audit-failed:"))
    );
    assert!(events.iter().all(|event| !event.starts_with("key-cache:")
        && !event.starts_with("publish:")
        && !event.starts_with("mapping:")
        && !event.starts_with("metric:")));
}

#[tokio::test]
async fn postgres_pinned_rows() {
    Box::pin(postgres::pinned_rows()).await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    Box::pin(postgres::failure_effects()).await;
}

#[test]
fn prisma_null_team_lists_decode_as_empty() {
    let mut record: TeamRecord = serde_json::from_str(
        r#"{"team_id":"team-1","members_with_roles":[],"admins":["a1"],"members":null,"models":null}"#,
    )
    .unwrap();
    fill_prisma_team_lists(&mut record);
    let team = decode_team_record(Some(&record)).unwrap().unwrap();
    assert_eq!(team.fields.base.admins, vec![String::from("a1")]);
    assert!(team.fields.base.members.is_empty());
    assert!(team.fields.base.models.is_empty());
}

#[test]
fn prisma_null_token_models_decode_as_empty() {
    let token = decode_token_row(r#"{"token":"hashed","team_id":"team-1","models":null}"#).unwrap();
    assert!(token.models.is_empty());
    let kept = decode_token_row(r#"{"token":"hashed","models":["gpt-4"]}"#).unwrap();
    assert_eq!(kept.models, vec![JsonData::String(String::from("gpt-4"))]);
}
