#![cfg(test)]

use std::collections::BTreeSet;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::member::MemberRole;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use rust_decimal::Decimal;
use tokio::time::timeout;

use crate::access_group_sync::team::TEAM_ADVISORY_LOCK_SQL;
use crate::member_request_contracts::members::OneOrMany;
use crate::team_member_identity::audit::schedule_team_member_add_audit_logs;
use crate::team_member_identity::duplicates::{
    DuplicateMembers, team_member_add_duplication_check,
};
use crate::team_member_identity::role::{role_change, update_team_member_role};
use crate::team_member_identity::validation::team_call_validation_checks;

mod support;

const ROSTER_U1_ADMIN: &str = r#"[{"user_id":"u1","role":"admin"},{"user_id":"u2","role":"user"}]"#;
const ROSTER_U1_U2_U3: &str = r#"[{"user_id":"u1","role":"admin"},{"user_id":"u2","role":"user"},{"user_id":"u3","role":"user"}]"#;

#[test]
fn missing_db() {
    let only = OneOrMany::One(support::member(Some("u1"), None, MemberRole::User));
    let error = team_call_validation_checks(false, Some("team-1"), Some(&only)).unwrap_err();
    let rejected = support::failure(&error);
    assert_eq!(rejected.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(rejected.detail, support::detail("No db connected"));
}

#[test]
fn missing_team_id() {
    let only = OneOrMany::One(support::member(Some("u1"), None, MemberRole::User));
    let error = team_call_validation_checks(true, None, Some(&only)).unwrap_err();
    let rejected = support::failure(&error);
    assert_eq!(rejected.status, StatusCode::BAD_REQUEST);
    assert_eq!(rejected.detail, support::detail("No team id passed in"));
}

#[test]
fn missing_member() {
    let error = team_call_validation_checks(true, Some("team-1"), None).unwrap_err();
    let rejected = support::failure(&error);
    assert_eq!(rejected.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        rejected.detail,
        support::detail("No member/members passed in")
    );
}

#[test]
fn duplicate_member() {
    let existing = vec![support::member(
        Some("u1"),
        Some("u1@example.com"),
        MemberRole::User,
    )];
    let request = OneOrMany::One(support::member(Some("u1"), None, MemberRole::User));
    let error = team_member_add_duplication_check(&request, &existing).unwrap_err();
    let exception = error.proxy_exception().unwrap();
    assert_eq!(exception.error_type, "team_member_already_in_team");
    assert!(exception.message.contains("u1@example.com"));
    assert_eq!(error.failure(), None);
}

#[test]
fn duplicate_param_code() {
    let existing = vec![support::member(
        None,
        Some("u1@example.com"),
        MemberRole::User,
    )];
    let request = OneOrMany::One(support::member(
        None,
        Some("u1@example.com"),
        MemberRole::User,
    ));
    let error = team_member_add_duplication_check(&request, &existing).unwrap_err();
    let exception = error.proxy_exception().unwrap();
    assert_eq!(exception.param.as_deref(), Some("member"));
    assert_eq!(exception.code, "400");
}

#[test]
fn empty_member_list_duplicate() {
    let members = OneOrMany::Many(Vec::new());
    team_call_validation_checks(true, Some("team-1"), Some(&members)).unwrap();
    team_call_validation_checks(true, Some(""), Some(&members)).unwrap();
    let existing = vec![support::member(Some("u1"), None, MemberRole::User)];
    let error = team_member_add_duplication_check(&members, &existing).unwrap_err();
    assert_eq!(
        error.proxy_exception().unwrap().error_type,
        "team_member_already_in_team"
    );
}

#[test]
fn double_match_logs() {
    let existing = vec![support::member(
        Some("u1"),
        Some("u1@example.com"),
        MemberRole::User,
    )];
    let request = OneOrMany::One(support::member(
        Some("u1"),
        Some("u1@example.com"),
        MemberRole::User,
    ));
    let (guard, log) = support::capture_log();
    let outcome = team_member_add_duplication_check(&request, &existing).unwrap();
    drop(guard);
    assert_eq!(outcome, DuplicateMembers::Logged);
    assert!(support::logged_text(&log).contains("Some users are already in team"));
}

#[test]
fn request_duplicates_not_preflighted() {
    let request = OneOrMany::Many(vec![
        support::member(Some("u1"), None, MemberRole::User),
        support::member(Some("u1"), None, MemberRole::User),
    ]);
    let (guard, log) = support::capture_log();
    let outcome = team_member_add_duplication_check(&request, &[]).unwrap();
    drop(guard);
    assert_eq!(outcome, DuplicateMembers::None);
    assert!(support::logged_text(&log).is_empty());
}

#[tokio::test]
async fn scalar_admin_without_license() {
    let admin = OneOrMany::One(support::member(Some("u1"), None, MemberRole::Admin));
    team_call_validation_checks(true, Some("team-1"), Some(&admin)).unwrap();
    let existing = vec![support::member(Some("u1"), None, MemberRole::User)];
    let error = team_member_add_duplication_check(&admin, &existing).unwrap_err();
    assert_eq!(
        error.proxy_exception().unwrap().param.as_deref(),
        Some("member")
    );
    let team = support::team_base("team-1", None, Vec::new());
    let request = support::request(admin, None, None, None);
    let caller = support::team_caller(Some("u1"), None);
    let available = support::teams(&["team-1"]);
    let denied = support::permissions(
        &support::access(None),
        &team,
        &request,
        &caller,
        Some(&available),
    )
    .await
    .unwrap_err();
    assert_eq!(
        support::failure(&denied).detail,
        support::detail(
            "Available-team self-join cannot assign 'admin' role. Only proxy/team/org admins can add admins to a team."
        )
    );
}

#[tokio::test]
async fn batch_admin_without_license() {
    let members = OneOrMany::Many(vec![
        support::member(Some("u1"), None, MemberRole::Admin),
        support::member(Some("u2"), None, MemberRole::User),
    ]);
    team_call_validation_checks(true, Some("team-1"), Some(&members)).unwrap();
    let existing = vec![support::member(Some("u2"), None, MemberRole::User)];
    let outcome = team_member_add_duplication_check(&members, &existing).unwrap();
    assert_eq!(outcome, DuplicateMembers::Logged);
}

#[tokio::test]
async fn available_team_self_join() {
    let team = support::team_base("team-1", None, Vec::new());
    let request = support::request(
        OneOrMany::One(support::member(Some("u1"), None, MemberRole::User)),
        None,
        None,
        None,
    );
    let caller = support::team_caller(Some("u1"), None);
    let available = support::teams(&["team-1"]);
    support::permissions(
        &support::access(None),
        &team,
        &request,
        &caller,
        Some(&available),
    )
    .await
    .unwrap();
    let empty = support::request(OneOrMany::Many(Vec::new()), None, None, None);
    support::permissions(
        &support::access(None),
        &team,
        &empty,
        &caller,
        Some(&available),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn unavailable_team_403() {
    let team = support::team_base("team-1", None, Vec::new());
    let request = support::request(
        OneOrMany::One(support::member(Some("u1"), None, MemberRole::User)),
        None,
        None,
        None,
    );
    let caller = support::team_caller(Some("u1"), None);
    let available = support::teams(&["team-2"]);
    let error = support::permissions(
        &support::access(None),
        &team,
        &request,
        &caller,
        Some(&available),
    )
    .await
    .unwrap_err();
    let rejected = support::failure(&error);
    assert_eq!(rejected.status, StatusCode::FORBIDDEN);
    assert_eq!(
        rejected.detail,
        support::detail(
            "Call not allowed. User not proxy admin OR team admin. route=/team/member_add, team_id=team-1"
        )
    );
}

#[tokio::test]
async fn self_join_controls_403() {
    let team = support::team_base("team-1", None, Vec::new());
    let caller = support::team_caller(Some("u1"), None);
    let available = support::teams(&["team-1"]);
    let access = support::access(None);
    let self_member = support::member(Some("u1"), None, MemberRole::User);
    let budget = support::request(
        OneOrMany::One(self_member.clone()),
        Some(Decimal::ZERO),
        None,
        None,
    );
    let duration = support::request(OneOrMany::One(self_member.clone()), None, Some(""), None);
    let models = support::request(OneOrMany::One(self_member), None, None, Some(Vec::new()));
    let message = "Available-team self-join cannot set per-member budget or model controls (max_budget_in_team, budget_duration, allowed_models); these are admin-only.";
    for request in [&budget, &duration, &models] {
        let error = support::permissions(&access, &team, request, &caller, Some(&available))
            .await
            .unwrap_err();
        let rejected = support::failure(&error);
        assert_eq!(rejected.status, StatusCode::FORBIDDEN);
        assert_eq!(rejected.detail, support::detail(message));
    }
}

#[tokio::test]
async fn self_join_admin_403() {
    let team = support::team_base("team-1", None, Vec::new());
    let request = support::request(
        OneOrMany::One(support::member(Some("u1"), None, MemberRole::Admin)),
        None,
        None,
        None,
    );
    let caller = support::team_caller(Some("u1"), None);
    let available = support::teams(&["team-1"]);
    let error = support::permissions(
        &support::access(None),
        &team,
        &request,
        &caller,
        Some(&available),
    )
    .await
    .unwrap_err();
    let rejected = support::failure(&error);
    assert_eq!(rejected.status, StatusCode::FORBIDDEN);
    assert_eq!(
        rejected.detail,
        support::detail(
            "Available-team self-join cannot assign 'admin' role. Only proxy/team/org admins can add admins to a team."
        )
    );
}

#[tokio::test]
async fn self_join_identity_403() {
    let team = support::team_base("team-1", None, Vec::new());
    let available = support::teams(&["team-1"]);
    let access = support::access(None);
    let caller = support::team_caller(Some("u1"), None);
    let other = support::request(
        OneOrMany::One(support::member(Some("u2"), None, MemberRole::User)),
        None,
        None,
        None,
    );
    let by_email = support::request(
        OneOrMany::One(support::member(
            None,
            Some("u1@example.com"),
            MemberRole::User,
        )),
        None,
        None,
        None,
    );
    let anonymous = support::request(
        OneOrMany::One(support::member(Some("u1"), None, MemberRole::User)),
        None,
        None,
        None,
    );
    let message = "Available-team self-join can only add the caller (user_id must match the authenticated user's user_id).";
    let requests = [&other, &by_email];
    for request in requests {
        let error = support::permissions(&access, &team, request, &caller, Some(&available))
            .await
            .unwrap_err();
        assert_eq!(support::failure(&error).detail, support::detail(message));
    }
    let empty_caller = support::team_caller(Some(""), None);
    let error = support::permissions(&access, &team, &anonymous, &empty_caller, Some(&available))
        .await
        .unwrap_err();
    assert_eq!(support::failure(&error).detail, support::detail(message));
}

#[tokio::test]
async fn admin_scope_bypass() {
    let roster = vec![
        support::member(Some("team-admin"), None, MemberRole::Admin),
        support::member(Some("u1"), None, MemberRole::User),
    ];
    let team = support::team_base("team-1", Some("org-1"), roster);
    let request = support::request(
        OneOrMany::One(support::member(Some("u1"), None, MemberRole::User)),
        None,
        None,
        None,
    );
    let unavailable = support::teams(&["team-2"]);
    let proxy_admin = support::team_caller(Some("admin-user"), Some(UserRole::ProxyAdmin));
    support::permissions(
        &support::access(None),
        &team,
        &request,
        &proxy_admin,
        Some(&unavailable),
    )
    .await
    .unwrap();
    let team_admin = support::team_caller(Some("team-admin"), None);
    support::permissions(
        &support::access(None),
        &team,
        &request,
        &team_admin,
        Some(&unavailable),
    )
    .await
    .unwrap();
    let org_admin = support::team_caller(Some("org-admin"), None);
    support::permissions(
        &support::access(Some(("org-admin", "org-1"))),
        &team,
        &request,
        &org_admin,
        Some(&unavailable),
    )
    .await
    .unwrap();
}

#[test]
fn missing_role_team() {
    let error = role_change("team-1", "u1", &MemberRole::User, None, None).unwrap_err();
    let rejected = support::failure(&error);
    assert_eq!(rejected.status, StatusCode::NOT_FOUND);
    assert_eq!(
        rejected.detail,
        support::detail("Team id=team-1 does not exist in db")
    );
}

#[test]
fn missing_role_member() {
    let locked = vec![support::member(Some("u2"), None, MemberRole::User)];
    let error = role_change("team-1", "u1", &MemberRole::User, None, Some(locked)).unwrap_err();
    let rejected = support::failure(&error);
    assert_eq!(rejected.status, StatusCode::NOT_FOUND);
    assert_eq!(
        rejected.detail,
        support::detail("User u1 is not a member of team team-1")
    );
}

#[test]
fn role_email_fallback() {
    let roster = vec![support::member(
        Some("u1"),
        Some("old@example.com"),
        MemberRole::Admin,
    )];
    let (_, empty_email) = role_change(
        "team-1",
        "u1",
        &MemberRole::User,
        Some(""),
        Some(roster.clone()),
    )
    .unwrap();
    assert_eq!(
        empty_email[0].base.user_email.as_deref(),
        Some("old@example.com")
    );
    let (_, new_email) = role_change(
        "team-1",
        "u1",
        &MemberRole::User,
        Some("new@example.com"),
        Some(roster.clone()),
    )
    .unwrap();
    assert_eq!(
        new_email[0].base.user_email.as_deref(),
        Some("new@example.com")
    );
    let (_, kept_email) =
        role_change("team-1", "u1", &MemberRole::User, None, Some(roster)).unwrap();
    assert_eq!(
        kept_email[0].base.user_email.as_deref(),
        Some("old@example.com")
    );
    assert_eq!(kept_email[0].role, MemberRole::User);
}

#[test]
fn role_update_order() {
    let roster = vec![
        support::member(Some("u3"), Some("u3@example.com"), MemberRole::User),
        support::member(Some("u1"), Some("u1@example.com"), MemberRole::User),
        support::member(Some("u1"), None, MemberRole::User),
        support::member(Some("u2"), Some("u2@example.com"), MemberRole::Admin),
    ];
    let (before, after) = role_change(
        "team-1",
        "u1",
        &MemberRole::Admin,
        Some("new@example.com"),
        Some(roster.clone()),
    )
    .unwrap();
    assert_eq!(before, roster);
    assert_eq!(support::ids(&after), ["u3", "u1", "u1", "u2"]);
    assert_eq!(after[0], roster[0]);
    assert_eq!(after[1].role, MemberRole::Admin);
    assert_eq!(after[1].base.user_email.as_deref(), Some("new@example.com"));
    assert_eq!(after[2].role, MemberRole::Admin);
    assert_eq!(after[2].base.user_email.as_deref(), Some("new@example.com"));
    assert_eq!(after[3], roster[3]);
}

#[tokio::test]
async fn add_audit_disabled() {
    let harness = support::audit_harness(false);
    let users = vec![support::user_row("u2", "u2@example.com")];
    let existing = BTreeSet::new();
    let before = vec![support::member(
        Some("u1"),
        Some("u1@example.com"),
        MemberRole::Admin,
    )];
    let after = vec![
        before[0].clone(),
        support::member(Some("u2"), Some("u2@example.com"), MemberRole::User),
    ];
    let caller = support::audit_caller(Some("admin-user"));
    let entry = support::add_audit(&users, &existing, &before, &after, &caller);
    let spawner = harness.task_spawner();
    schedule_team_member_add_audit_logs(&harness.service, &spawner, &entry).unwrap();
    assert_eq!(harness.spawner.kept(), 0);
    harness.spawner.run_all().await;
    assert!(harness.repository.inserted().is_empty());
}

#[tokio::test]
async fn new_users_before_team_audit() {
    let harness = support::audit_harness(true);
    let users = vec![
        support::user_row("u1", "u1@example.com"),
        support::user_row("u2", "u2@example.com"),
        support::user_row("u3", "u3@example.com"),
    ];
    let existing: BTreeSet<String> = ["u1".to_owned()].into_iter().collect();
    let first = support::member(Some("u1"), Some("u1@example.com"), MemberRole::Admin);
    let second = support::member(Some("u2"), Some("u2@example.com"), MemberRole::User);
    let third = support::member(Some("u3"), Some("u3@example.com"), MemberRole::User);
    let before = vec![first.clone()];
    let after = vec![first, second, third];
    let caller = support::audit_caller(Some("admin-user"));
    let entry = support::add_audit(&users, &existing, &before, &after, &caller);
    let spawner = harness.task_spawner();
    schedule_team_member_add_audit_logs(&harness.service, &spawner, &entry).unwrap();
    assert_eq!(harness.spawner.kept(), 3);
    harness.spawner.run_all().await;
    let inserted = harness.repository.inserted();
    assert_eq!(inserted.len(), 3);
    assert_eq!(inserted[0].action, AuditAction::Created);
    assert_eq!(inserted[0].object_id, "u2");
    assert_eq!(inserted[1].action, AuditAction::Created);
    assert_eq!(inserted[1].object_id, "u3");
    assert_eq!(inserted[2].action, AuditAction::Updated);
    assert_eq!(inserted[2].object_id, "team-1");
    assert_eq!(inserted[2].table_name, AuditTable::Team);
    assert_eq!(inserted[0].before_value, None);
    assert_eq!(inserted[0].changed_by.as_deref(), Some("admin-user"));
    let created = inserted[0].updated_values.as_ref().unwrap();
    assert_eq!(
        created.get("user_id").and_then(|value| value.as_str()),
        Some("u2")
    );
    assert_eq!(created.get("user_alias"), None);
}

#[tokio::test]
async fn postgres_role_reread() {
    let harness = support::PostgresHarness::open().await;
    harness.seed_team("team-1", ROSTER_U1_ADMIN).await;
    let holder = harness.pool.get().await.unwrap();
    holder.batch_execute("BEGIN").await.unwrap();
    holder
        .query(TEAM_ADVISORY_LOCK_SQL, &[&"team-1"])
        .await
        .unwrap();
    holder
        .execute(support::SET_ROSTER, &[&"team-1", &ROSTER_U1_U2_U3])
        .await
        .unwrap();
    let mut client = harness.store.session().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    let mut pending = Box::pin(update_team_member_role(
        &transaction,
        "team-1",
        "u1",
        MemberRole::User,
        Some("u1@example.com"),
    ));
    timeout(Duration::from_millis(150), &mut pending)
        .await
        .unwrap_err();
    holder.batch_execute("COMMIT").await.unwrap();
    drop(holder);
    let (before, after) = pending.await.unwrap();
    transaction.commit().await.unwrap();
    let stored = harness.roster("team-1").await;
    assert_eq!(support::ids(&before), ["u1", "u2", "u3"]);
    assert_eq!(support::ids(&after), ["u1", "u2", "u3"]);
    assert_eq!(stored, after);
    assert_eq!(stored[0].role, MemberRole::User);
    assert_eq!(stored[0].base.user_email.as_deref(), Some("u1@example.com"));
    harness.close().await;
}
