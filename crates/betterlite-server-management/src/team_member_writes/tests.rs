#![cfg(test)]

mod postgres;
mod support;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering::Relaxed;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::{Member, MemberRole};
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_models::decisions::Json;

use crate::member_request_contracts::members::{
    OneOrMany, TeamMemberAddRequest, TeamMemberDeleteRequest, TeamMemberUpdateRequest,
};
use crate::team_member_writes::error::MemberWriteError;
use crate::team_member_writes::ports::MemberUpdateInput;
use crate::team_member_writes::response::{TeamAddMemberResponse, TeamMemberUpdateResponse};
use support::{
    AddFixture, CapturedPlan, EventLog, SessionFailure, UpdateFixture, add_fixture, admin,
    assert_step_order, member, member_auth, membership, metadata, plain_user, proxy_admin, team,
    team_admin, team_with_alias, team_with_metadata, team_with_organization, update_fixture, user,
};

fn add_request(body: &str) -> TeamMemberAddRequest {
    serde_json::from_str(body).unwrap()
}

fn update_request(body: &str) -> TeamMemberUpdateRequest {
    let value: Json = serde_json::from_str(body).unwrap();
    TeamMemberUpdateRequest::from_value(&value).unwrap()
}

fn body_fields(body: &str) -> BTreeMap<String, JsonData> {
    serde_json::from_str(body).unwrap()
}

fn seeded_add() -> AddFixture {
    let fixture = add_fixture();
    fixture.lookup.set_team(team("t1", &[]));
    fixture
}

fn seeded_update(roster: &[Member]) -> UpdateFixture {
    let fixture = update_fixture();
    let memberships: Vec<LiteLLMTeamMembership> = roster
        .iter()
        .filter_map(|entry| entry.base.user_id.as_deref())
        .map(|user_id| membership(user_id, "t1", None))
        .collect();
    fixture.seed_team(team("t1", roster), memberships);
    fixture
}

async fn run_update(
    fixture: &UpdateFixture,
    body: &str,
    auth: &UserAPIKeyAuth,
) -> Result<TeamMemberUpdateResponse, MemberWriteError> {
    let request = update_request(body);
    let provided = body_fields(body);
    let input = MemberUpdateInput {
        request: &request,
        team_id: Some("t1"),
        provided: &provided,
    };
    fixture.update(&input, auth).await
}

fn no_identity_request() -> TeamMemberUpdateRequest {
    TeamMemberUpdateRequest {
        base: TeamMemberDeleteRequest {
            user_id: None,
            user_email: None,
            team_id: String::from("t1"),
        },
        max_budget_in_team: None,
        role: None,
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        allowed_models: None,
        temp_budget_increase: None,
        temp_budget_expiry: None,
    }
}

fn assert_no_event(log: &EventLog, prefix: &str) {
    assert!(
        log.events().iter().all(|event| !event.starts_with(prefix)),
        "{:?}",
        log.events()
    );
}

#[tokio::test]
async fn add_member() {
    let fixture = seeded_add();
    fixture.session.set_result(
        vec![plain_user("u1")],
        vec![user("u1", Some("u1@example.com"), &["t1"])],
        vec![membership("u1", "t1", None)],
    );
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u1"}}"#);
    let response: TeamAddMemberResponse = fixture.add(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.updated_users.len(), 1);
    assert_eq!(response.updated_team_memberships.len(), 1);
    assert_eq!(response.team.fields.base.members_with_roles.len(), 1);
    assert_eq!(fixture.session.recorded_request().unwrap().team_id, "t1");
}

#[tokio::test]
async fn update_role() {
    let fixture = seeded_update(&[plain_user("u1")]);
    fixture
        .session
        .set_role_change(vec![plain_user("u1")], vec![admin("u1")]);
    let response = run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1","role":"admin"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(response.user_id, "u1");
    assert_eq!(
        fixture.session.captured_plan().unwrap().role,
        Some(MemberRole::Admin)
    );
    assert_no_event(&fixture.log, "membership-evict");
}

#[tokio::test]
async fn non_admin_denied() {
    let fixture = seeded_add();
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u2"}}"#);
    let error = fixture.add(&request, &member_auth("u2")).await.unwrap_err();
    assert_eq!(error.status(), 403);
    assert!(error.to_string().contains("route=/team/member_add"));
    assert_no_event(&fixture.log, "add:");
}

#[tokio::test]
async fn postgres_pinned_rows() {
    postgres::pinned_rows().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    postgres::failure_effects().await;
}

#[test]
fn add_required_fields() {
    let missing_member: Json = serde_json::from_str(r#"{"team_id":"t1"}"#).unwrap();
    TeamMemberAddRequest::from_value(&missing_member).unwrap_err();
    let missing_team: Json =
        serde_json::from_str(r#"{"member":{"user_id":"u1","role":"user"}}"#).unwrap();
    TeamMemberAddRequest::from_value(&missing_team).unwrap_err();
}

#[tokio::test]
async fn invalid_duration() {
    let fixture = seeded_add();
    let request = add_request(
        r#"{"team_id":"t1","member":{"role":"user","user_id":"u1"},"budget_duration":"two weeks"}"#,
    );
    let error = fixture.add(&request, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 400);
    // B2317 owns this wording; LiteLLM quotes the rejected value instead, as the update oracle case records
    assert_eq!(
        error.to_string(),
        "invalid budget_duration: use a format like '1h', '24h', '7d', or '30d'"
    );
    assert_no_event(&fixture.log, "lookup:");
}

#[tokio::test]
async fn add_db_only_lookup() {
    let fixture = seeded_add();
    fixture
        .session
        .set_result(vec![plain_user("u1")], Vec::new(), Vec::new());
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u1"}}"#);
    fixture.add(&request, &proxy_admin()).await.unwrap();
    assert_step_order(&fixture.log.events(), &["lookup:t1", "add:t1"]);
}

#[tokio::test]
async fn add_missing_team_404() {
    let fixture = add_fixture();
    fixture.lookup.fail();
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u1"}}"#);
    let error = fixture.add(&request, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 404);
    assert!(error.to_string().contains("Team doesn't exist in db"));
    assert_no_event(&fixture.log, "add:");
}

#[tokio::test]
async fn duplicate_before_permission() {
    let fixture = add_fixture();
    fixture.lookup.set_team(team("t1", &[plain_user("u1")]));
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u1"}}"#);
    let error = fixture.add(&request, &member_auth("u2")).await.unwrap_err();
    assert!(matches!(error, MemberWriteError::Proxy(_)));
    assert_no_event(&fixture.log, "add:");
}

#[tokio::test]
async fn available_self_join() {
    let mut fixture = add_fixture();
    fixture.available_teams = Some(vec![String::from("t1")]);
    fixture.lookup.set_team(team("t1", &[]));
    fixture
        .identity
        .add_user(user("u2", Some("u2@example.com"), &[]));
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u2"}}"#);
    fixture.add(&request, &member_auth("u2")).await.unwrap();
    assert_no_event(&fixture.log, "created-audit:");
}

#[tokio::test]
async fn provisioning_before_add() {
    let fixture = add_fixture();
    fixture.lookup.set_team(team("t1", &[admin("boss")]));
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u9"}}"#);
    let error = fixture
        .add(&request, &team_admin("boss", "t1"))
        .await
        .unwrap_err();
    assert_eq!(error.status(), 403);
    assert_no_event(&fixture.log, "add:");
}

#[tokio::test]
async fn identity_partial_effects() {
    let fixture = seeded_add();
    fixture
        .identity
        .add_user(user("u1", Some("a@example.com"), &[]));
    fixture
        .identity
        .add_user(user("u2", Some("b@example.com"), &[]));
    let request = add_request(
        r#"{"team_id":"t1","member":[{"user_email":"a@example.com","role":"user"},{"user_id":"u2","role":"user"}]}"#,
    );
    fixture.add(&request, &proxy_admin()).await.unwrap();
    let recorded = fixture.session.recorded_request().unwrap();
    let entries = match recorded.member {
        OneOrMany::Many(members) => members,
        OneOrMany::One(single) => vec![single],
    };
    assert_eq!(entries[0].base.user_id.as_deref(), Some("u1"));
    assert_eq!(entries[1].base.user_email.as_deref(), Some("b@example.com"));
}

#[tokio::test]
async fn add_cache_order() {
    let fixture = add_fixture();
    fixture.lookup.set_team(team_with_alias("t1", "alias", &[]));
    fixture.session.set_result(
        vec![plain_user("u1")],
        vec![user("u1", None, &["t1"])],
        vec![membership("u1", "t1", None)],
    );
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u1"}}"#);
    fixture.add(&request, &proxy_admin()).await.unwrap();
    assert_step_order(
        &fixture.log.events(),
        &[
            "add:t1",
            "team-cache:t1:alias",
            "user-cache:u1",
            "membership-evict:u1:t1",
        ],
    );
}

#[tokio::test]
async fn add_response_expansion() {
    let fixture = add_fixture();
    fixture.lookup.set_team(team_with_alias("t1", "alias", &[]));
    fixture.session.set_result(
        vec![plain_user("u1")],
        vec![user("u1", Some("u1@example.com"), &["t1"])],
        vec![membership("u1", "t1", None)],
    );
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u1"}}"#);
    let response = fixture.add(&request, &proxy_admin()).await.unwrap();
    let body = serde_json::to_string(&response).unwrap();
    assert!(body.contains("\"team_id\":\"t1\""));
    assert!(body.contains("\"team_alias\":\"alias\""));
    assert!(body.contains("\"updated_users\":["));
    assert!(body.contains("\"updated_team_memberships\":["));
}

#[tokio::test]
async fn metric_warning_continues() {
    let fixture = seeded_add();
    fixture.session.set_result(
        vec![plain_user("u1")],
        vec![user("u1", None, &["t1"])],
        vec![membership("u1", "t1", None)],
    );
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u1"}}"#);
    let response = fixture.add(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.team.fields.base.members_with_roles.len(), 1);
    assert!(
        fixture
            .log
            .events()
            .iter()
            .any(|event| event.starts_with("metric:"))
    );
    assert!(
        fixture
            .log
            .events()
            .iter()
            .any(|event| event.starts_with("created-audit:u1"))
    );
}

#[tokio::test]
async fn add_cache_failure_committed() {
    let fixture = seeded_add();
    fixture.eviction.fail.store(true, Relaxed);
    fixture.session.set_result(
        vec![plain_user("u1")],
        vec![user("u1", None, &["t1"])],
        vec![membership("u1", "t1", None)],
    );
    let request = add_request(r#"{"team_id":"t1","member":{"role":"user","user_id":"u1"}}"#);
    let error = fixture.add(&request, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 500);
    assert_step_order(&fixture.log.events(), &["add:t1", "membership-evict:u1:t1"]);
    assert_no_event(&fixture.log, "created-audit:");
}

#[tokio::test]
async fn update_missing_db() {
    let fixture = seeded_update(&[plain_user("u1")]);
    let request = update_request(r#"{"team_id":"t1","user_id":"u1"}"#);
    let provided = body_fields(r#"{"team_id":"t1","user_id":"u1"}"#);
    let input = MemberUpdateInput {
        request: &request,
        team_id: Some("t1"),
        provided: &provided,
    };
    let error = fixture
        .update_without_session(&input, &proxy_admin())
        .await
        .unwrap_err();
    assert_eq!(error.status(), 500);
    assert_eq!(error.to_string(), "No db connected");
}

#[tokio::test]
async fn update_missing_team_id() {
    let fixture = seeded_update(&[plain_user("u1")]);
    // a body without team_id is a 422 at both servers; this pins the handler's own null-team-id guard
    let request = update_request(r#"{"team_id":"t1","user_id":"u1"}"#);
    let provided = body_fields(r#"{"team_id":"t1","user_id":"u1"}"#);
    let input = MemberUpdateInput {
        request: &request,
        team_id: None,
        provided: &provided,
    };
    let error = fixture.update(&input, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(error.to_string(), "No team id passed in");
}

#[tokio::test]
async fn update_missing_identity() {
    let fixture = seeded_update(&[plain_user("u1")]);
    let request = no_identity_request();
    let provided = BTreeMap::new();
    let input = MemberUpdateInput {
        request: &request,
        team_id: Some("t1"),
        provided: &provided,
    };
    let error = fixture.update(&input, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(
        error.to_string(),
        "Either user_id or user_email needs to be passed in"
    );
}

#[tokio::test]
async fn update_missing_team_400() {
    let fixture = update_fixture();
    let request = update_request(r#"{"team_id":"t1","user_id":"u1"}"#);
    let provided = body_fields(r#"{"team_id":"t1","user_id":"u1"}"#);
    let input = MemberUpdateInput {
        request: &request,
        team_id: Some("t1"),
        provided: &provided,
    };
    let error = fixture.update(&input, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(error.to_string(), "Team id=t1 does not exist in db");
}

#[tokio::test]
async fn org_admin_update() {
    let fixture = update_fixture();
    fixture.seed_team(
        team_with_organization("t1", "org1", &[plain_user("u1")]),
        vec![membership("u1", "t1", None)],
    );
    fixture.org_admins.grant("boss", "org1");
    let response = run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1","tpm_limit":5}"#,
        &member_auth("boss"),
    )
    .await
    .unwrap();
    assert_eq!(response.user_id, "u1");
    assert_step_order(
        &fixture.log.events(),
        &["update:t1:u1", "membership-evict:u1:t1"],
    );
}

#[tokio::test]
async fn denied_update_route_detail() {
    let fixture = seeded_update(&[plain_user("u1")]);
    let error = run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1"}"#,
        &member_auth("u1"),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status(), 403);
    assert_eq!(
        error.to_string(),
        "Call not allowed. User not proxy admin OR team admin. route=/team/member_delete, team_id=t1"
    );
}

#[tokio::test]
async fn info_unlimited_keys() {
    let fixture = seeded_update(&[plain_user("u1")]);
    run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert!(
        fixture
            .log
            .events()
            .iter()
            .any(|event| event == "info-keys:None")
    );
}

#[tokio::test]
async fn user_id_before_email() {
    let fixture = seeded_update(&[
        member(Some("u1"), Some("a@example.com"), "user"),
        member(Some("u2"), Some("a@example.com"), "user"),
    ]);
    run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u2","user_email":"a@example.com"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    let plan: CapturedPlan = fixture.session.captured_plan().unwrap();
    assert_eq!(plan.user_id, "u2");
    assert_eq!(plan.user_email.as_deref(), Some("a@example.com"));
}

#[tokio::test]
async fn first_email_match() {
    let fixture = seeded_update(&[
        member(Some("u1"), Some("a@example.com"), "user"),
        member(Some("u2"), Some("a@example.com"), "user"),
    ]);
    run_update(
        &fixture,
        r#"{"team_id":"t1","user_email":"a@example.com"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(fixture.session.captured_plan().unwrap().user_id, "u1");
}

#[tokio::test]
async fn email_not_found() {
    let fixture = seeded_update(&[plain_user("u1")]);
    let error = run_update(
        &fixture,
        r#"{"team_id":"t1","user_email":"zz@example.com"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status(), 400);
    assert!(
        error
            .to_string()
            .starts_with("User id doesn't exist in team table. Data=")
    );
}

#[tokio::test]
async fn explicit_nonroster_budget() {
    let fixture = seeded_update(&[plain_user("u1")]);
    let response = run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u9","max_budget_in_team":10}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(response.user_id, "u9");
    let plan = fixture.session.captured_plan().unwrap();
    assert!(plan.existing_budget_id.is_none());
    assert!(plan.role.is_none());
}

#[tokio::test]
async fn membership_budget_from_matching_row() {
    let fixture = update_fixture();
    fixture.seed_team(
        team("t1", &[plain_user("u1"), plain_user("u2")]),
        vec![
            membership("u1", "t1", Some("budget-1")),
            membership("u2", "t1", Some("budget-2")),
        ],
    );
    run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u2"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(
        fixture
            .session
            .captured_plan()
            .unwrap()
            .existing_budget_id
            .as_deref(),
        Some("budget-2")
    );
}

#[tokio::test]
async fn role_budget_rollback() {
    let fixture = seeded_update(&[plain_user("u1")]);
    fixture.session.fail(SessionFailure {
        status: 500,
        message: String::from("boom"),
    });
    let error = run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1","role":"admin","max_budget_in_team":10}"#,
        &proxy_admin(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status(), 500);
    assert_no_event(&fixture.log, "membership-evict:");
    assert_no_event(&fixture.log, "membership-audit:");
}

#[tokio::test]
async fn default_budget_clone() {
    let with_default = update_fixture();
    let map = metadata(&[("team_member_budget_id", "budget-1")]);
    with_default.seed_team(
        team_with_metadata("t1", &map, &[plain_user("u1")]),
        vec![membership("u1", "t1", None)],
    );
    run_update(
        &with_default,
        r#"{"team_id":"t1","user_id":"u1"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(
        with_default
            .session
            .captured_plan()
            .unwrap()
            .team_default_budget_id
            .as_deref(),
        Some("budget-1")
    );
    let without_default = seeded_update(&[plain_user("u1")]);
    run_update(
        &without_default,
        r#"{"team_id":"t1","user_id":"u1"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(
        without_default
            .session
            .captured_plan()
            .unwrap()
            .team_default_budget_id,
        None
    );
}

#[tokio::test]
async fn budget_only_invalidation() {
    let fixture = seeded_update(&[plain_user("u1")]);
    run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1","max_budget_in_team":10}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    let plan = fixture.session.captured_plan().unwrap();
    assert_eq!(plan.team_id, "t1");
    assert_eq!(plan.actor, "admin");
    assert_eq!(plan.provided, ["max_budget_in_team", "team_id", "user_id"]);
    assert_step_order(
        &fixture.log.events(),
        &["update:t1:u1", "membership-evict:u1:t1"],
    );
    assert_no_event(&fixture.log, "membership-audit:");
}

#[tokio::test]
async fn role_only_no_budget_eviction() {
    let fixture = seeded_update(&[plain_user("u1")]);
    fixture
        .session
        .set_role_change(vec![plain_user("u1")], vec![admin("u1")]);
    run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1","role":"admin"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert_no_event(&fixture.log, "membership-evict:");
    assert!(
        fixture
            .log
            .events()
            .iter()
            .any(|event| event == "membership-audit:t1:1->1")
    );
}

#[tokio::test]
async fn role_audit_after_commit() {
    let fixture = seeded_update(&[plain_user("u1")]);
    fixture
        .session
        .set_role_change(vec![plain_user("u1")], vec![admin("u1")]);
    run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1","role":"admin"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert_step_order(
        &fixture.log.events(),
        &["update:t1:u1", "membership-audit:t1"],
    );
}

#[tokio::test]
async fn unchanged_role_no_audit() {
    let fixture = seeded_update(&[plain_user("u1")]);
    run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1","role":"user"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert_no_event(&fixture.log, "membership-audit:");
}

#[tokio::test]
async fn echoed_request_limits() {
    let fixture = seeded_update(&[plain_user("u1")]);
    let response = run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1","role":"admin","max_budget_in_team":12.5,"tpm_limit":3,"rpm_limit":4,"budget_duration":"1d","allowed_models":["m1"],"temp_budget_increase":1.5,"temp_budget_expiry":"2026-01-01T00:00:00Z"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    let body = serde_json::to_string(&response).unwrap();
    assert!(body.contains("\"max_budget_in_team\":12.5"));
    assert!(body.contains("\"tpm_limit\":3"));
    assert!(body.contains("\"allowed_models\":[\"m1\"]"));
    assert!(body.contains("\"temp_budget_expiry\":\"2026-01-01T00:00:00"));
    assert!(!body.contains("\"role\""));
}

#[tokio::test]
async fn error_passthrough() {
    let fixture = seeded_update(&[plain_user("u1")]);
    fixture.session.fail(SessionFailure {
        status: 402,
        message: String::from("budget exceeded"),
    });
    let error = run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1","max_budget_in_team":10}"#,
        &proxy_admin(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status(), 402);
    assert_eq!(error.to_string(), "budget exceeded");
    assert_no_event(&fixture.log, "membership-evict:");
}

#[tokio::test]
async fn update_admin_without_license() {
    let fixture = seeded_update(&[plain_user("u1")]);
    fixture
        .session
        .set_role_change(vec![plain_user("u1")], vec![admin("u1")]);
    run_update(
        &fixture,
        r#"{"team_id":"t1","user_id":"u1","role":"admin"}"#,
        &proxy_admin(),
    )
    .await
    .unwrap();
    assert_eq!(
        fixture.session.captured_plan().unwrap().role,
        Some(MemberRole::Admin)
    );
}
