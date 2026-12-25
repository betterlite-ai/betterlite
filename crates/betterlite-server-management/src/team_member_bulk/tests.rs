#![cfg(test)]
#![allow(
    clippy::shadow_unrelated,
    clippy::too_many_lines,
    reason = "each name states one LiteLLM behavior and asserts it end to end, and a scenario rebinds the error or response as it moves to the next call"
)]

mod postgres;
mod support;

use std::sync::Mutex;

use betterlite_auth::management_routes::KEY_MANAGEMENT_ROUTES;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::team_state::{AvailableTeams, AvailableTeamsDefect};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::{Member, MemberRole};
use betterlite_server_base::key_fields::values::Amount;
use rstest::rstest;
use rust_decimal::Decimal;

use super::bulk_add::BulkTeamMemberAdd;
use super::bulk_permissions::BulkTeamMemberPermissions;
use super::permissions::TeamMemberPermissions;
use super::ports::{TeamPermissionRow, TeamPermissionUpdate, UserIdentity};
use crate::member_request_contracts::members::OneOrMany;
use crate::team_member_writes::error::{InternalFailure, MemberWriteError};
use crate::team_request_contracts::bulk_add::BulkTeamMemberAddRequest;
use crate::team_request_contracts::permissions::{
    BulkPermissionUpdateRequest, PermissionUpdateRequest,
};
use support::{
    FakeAdd, FakeLookup, FakeReply, FakeTables, OrgAdmins, access, added, admin_viewer, identity,
    member, object, plain, plain_user, proxy_admin, row, strings, team, team_admin_member,
};

fn bulk_add_request(body: &str) -> BulkTeamMemberAddRequest {
    serde_json::from_str(body).unwrap()
}

fn permission_update(body: &str) -> PermissionUpdateRequest {
    serde_json::from_str(body).unwrap()
}

fn bulk_permission_update(body: &str) -> BulkPermissionUpdateRequest {
    serde_json::from_str(body).unwrap()
}

fn members(count: usize) -> Vec<Member> {
    (0..count)
        .map(|index| plain(&format!("member-{index}")))
        .collect()
}

fn identities(count: usize) -> Vec<UserIdentity> {
    (0..count)
        .map(|index| identity(&format!("member-{index}"), None))
        .collect()
}

fn request_with_members(
    team_id: &str,
    entries: Vec<Member>,
    max_budget: Option<Amount>,
) -> BulkTeamMemberAddRequest {
    BulkTeamMemberAddRequest {
        team_id: team_id.to_owned(),
        members: Some(entries),
        all_users: Some(false),
        max_budget_in_team: max_budget,
    }
}

#[tokio::test]
async fn bulk_all_users_replaces_input() {
    let reply = FakeReply::Added(added(
        vec![object(&[("user_id", "u1")]), object(&[("user_id", "u2")])],
        vec![object(&[("user_id", "u1")])],
    ));
    let first = member(Some("u1"), Some("u1@example.com"), "user");
    let second = plain("u2");
    let delegate = FakeAdd::with_users(
        reply,
        vec![identity("u1", Some("u1@example.com")), identity("u2", None)],
    );
    let service = BulkTeamMemberAdd {
        member_add: Some(&delegate),
    };
    let request = bulk_add_request(
        r#"{"team_id":"t1","members":[{"user_id":"body-only","role":"user"}],"all_users":true,"max_budget_in_team":10.5}"#,
    );
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.results.len(), 2);
    assert_eq!(response.total_requested, 2);
    assert_eq!(response.successful_additions, 2);
    assert_eq!(response.failed_additions, 0);
    assert!(response.updated_team.is_some());
    assert!(
        response
            .results
            .iter()
            .all(|result| result.user_id.as_deref() != Some("body-only"))
    );
    let recorded = delegate.requests.lock().unwrap().first().cloned().unwrap();
    assert_eq!(recorded.team_id, "t1");
    assert_eq!(recorded.member, OneOrMany::Many(vec![first, second]));
    let recorded_members = match recorded.member {
        OneOrMany::Many(entries) => entries,
        OneOrMany::One(entry) => vec![entry],
    };
    assert!(
        recorded_members
            .iter()
            .all(|entry| entry.role == MemberRole::User)
    );
    assert_eq!(recorded.max_budget_in_team, Some(Decimal::new(105, 1)));
    assert!(recorded.budget_duration.is_none());
    assert!(recorded.allowed_models.is_none());

    let refused = service.run(&request, &plain_user("u1")).await.unwrap_err();
    assert_eq!(refused.status(), 403);
    assert_eq!(
        refused.to_string(),
        "`all_users=true` is restricted to PROXY_ADMIN. Org/team admins must specify explicit member lists."
    );

    let supplied =
        bulk_add_request(r#"{"team_id":"t1","members":[{"user_id":"u1","role":"user"}]}"#);
    let delegated = service.run(&supplied, &proxy_admin()).await.unwrap();
    assert_eq!(delegated.results.len(), 1);
    let recorded = delegate.requests.lock().unwrap().last().cloned().unwrap();
    assert_eq!(recorded.member, OneOrMany::Many(vec![plain("u1")]));
    assert_eq!(recorded.max_budget_in_team, None);
}

#[tokio::test]
async fn bulk_empty_and_501() {
    let delegate = FakeAdd::new(FakeReply::Added(added(vec![], vec![])));
    let service = BulkTeamMemberAdd {
        member_add: Some(&delegate),
    };
    let empty = service
        .run(
            &bulk_add_request(r#"{"team_id":"t1","members":[]}"#),
            &proxy_admin(),
        )
        .await
        .unwrap_err();
    assert_eq!(empty.status(), 400);
    assert_eq!(empty.to_string(), "At least one member is required");
    let omitted = service
        .run(&bulk_add_request(r#"{"team_id":"t1"}"#), &proxy_admin())
        .await
        .unwrap_err();
    assert_eq!(omitted.status(), 400);
    assert_eq!(omitted.to_string(), "At least one member is required");
    let too_many = request_with_members("t1", members(501), None);
    let error = service.run(&too_many, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(
        error.to_string(),
        "Maximum 500 members can be added at once"
    );

    let boundary = request_with_members("t1", members(500), None);
    let accepted = service.run(&boundary, &proxy_admin()).await.unwrap();
    assert_eq!(accepted.total_requested, 500);
    assert_eq!(delegate.requests.lock().unwrap().len(), 1);

    let all_users = FakeAdd::with_users(FakeReply::Added(added(vec![], vec![])), identities(501));
    let over_all_users = BulkTeamMemberAdd {
        member_add: Some(&all_users),
    };
    let error = over_all_users
        .run(
            &bulk_add_request(r#"{"team_id":"t1","all_users":true}"#),
            &proxy_admin(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(
        error.to_string(),
        "Maximum 500 members can be added at once"
    );
}

#[tokio::test]
async fn bulk_first_match_and_null_rows() {
    let reply = FakeReply::Added(added(
        vec![
            object(&[("user_id", "u1"), ("user_email", "first@example.com")]),
            object(&[("user_id", "u1"), ("user_email", "second@example.com")]),
        ],
        vec![object(&[("user_id", "u1"), ("team_id", "t1")])],
    ));
    let service = BulkTeamMemberAdd {
        member_add: Some(&FakeAdd::new(reply)),
    };
    let request = request_with_members(
        "t1",
        vec![
            member(Some("u1"), Some("second@example.com"), "user"),
            member(None, Some("second@example.com"), "user"),
            member(None, Some("first@example.com"), "user"),
            plain("ghost"),
        ],
        None,
    );
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.successful_additions, 4);
    let results = &response.results;
    assert_eq!(
        results[0]
            .updated_user
            .as_ref()
            .and_then(|user| user.get("user_email")),
        Some(&JsonData::String(String::from("first@example.com")))
    );
    assert!(results[0].updated_team_membership.is_some());
    assert_eq!(
        results[1]
            .updated_user
            .as_ref()
            .and_then(|user| user.get("user_email")),
        Some(&JsonData::String(String::from("second@example.com")))
    );
    assert!(results[1].updated_team_membership.is_none());
    assert_eq!(
        results[2]
            .updated_user
            .as_ref()
            .and_then(|user| user.get("user_email")),
        Some(&JsonData::String(String::from("first@example.com")))
    );
    assert!(results[3].updated_user.is_none());
    assert!(results.iter().all(|result| result.success));
    assert!(results.iter().all(|result| result.error.is_none()));
}

#[tokio::test]
async fn bulk_delegate_failure_is_200() {
    let reply = FakeReply::Failed {
        status: 403,
        message: String::from("not allowed"),
    };
    let service = BulkTeamMemberAdd {
        member_add: Some(&FakeAdd::new(reply)),
    };
    let request = request_with_members(
        "t1",
        vec![
            member(Some("u1"), Some("first@example.com"), "user"),
            member(None, Some("second@example.com"), "user"),
        ],
        None,
    );
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.total_requested, 2);
    assert_eq!(response.successful_additions, 0);
    assert_eq!(response.failed_additions, 2);
    assert!(response.updated_team.is_none());
    assert_eq!(response.results[0].user_id.as_deref(), Some("u1"));
    assert_eq!(
        response.results[1].user_email.as_deref(),
        Some("second@example.com")
    );
    assert!(response.results.iter().all(|result| !result.success));
    assert!(
        response
            .results
            .iter()
            .all(|result| result.error.as_deref() == Some("not allowed"))
    );
    assert!(
        response
            .results
            .iter()
            .all(|result| result.updated_user.is_none())
    );
}

#[rstest]
#[case::proxy_admin(proxy_admin())]
#[case::admin_viewer(admin_viewer())]
#[case::team_admin(plain_user("boss"))]
#[case::org_admin(plain_user("org-admin"))]
#[tokio::test]
async fn read_scope_matrix(#[case] caller: UserAPIKeyAuth) {
    let roster = vec![team_admin_member("boss")];
    let lookup = FakeLookup::new(team(
        "t1",
        &roster,
        Some("org-1"),
        Some(&strings(&["/key/generate"])),
    ));
    let access = access(OrgAdmins::with_admin("org-admin", "org-1"));
    let absent = AvailableTeams::Absent;
    let service = TeamMemberPermissions {
        lookup: Some(&lookup),
        tables: None,
        access: Some(&access),
        available_teams: &absent,
    };
    let response = service.read("t1", &caller).await.unwrap();
    assert_eq!(
        response.team_member_permissions,
        Some(strings(&["/key/generate"]))
    );
    assert_eq!(response.team_id, "t1");
    assert_eq!(
        response.all_available_permissions,
        KEY_MANAGEMENT_ROUTES
            .iter()
            .map(|route| (*route).to_owned())
            .collect::<Vec<String>>()
    );

    let error = service
        .read("t1", &plain_user("stranger"))
        .await
        .unwrap_err();
    assert_eq!(error.status(), 403);
    assert_eq!(
        error.to_string(),
        "Call not allowed. User not proxy admin OR team admin. route=/team/member_add, team_id=t1"
    );

    let configured = AvailableTeams::Configured(strings(&["t1"]));
    let allowed = TeamMemberPermissions {
        lookup: Some(&lookup),
        tables: None,
        access: Some(&access),
        available_teams: &configured,
    };
    allowed.read("t1", &plain_user("stranger")).await.unwrap();

    let elsewhere = AvailableTeams::Configured(strings(&["other"]));
    let denied = TeamMemberPermissions {
        lookup: Some(&lookup),
        tables: None,
        access: Some(&access),
        available_teams: &elsewhere,
    };
    let error = denied
        .read("t1", &plain_user("stranger"))
        .await
        .unwrap_err();
    assert_eq!(error.status(), 403);

    let invalid = AvailableTeams::Invalid(AvailableTeamsDefect::NotAListOfStrings);
    let broken = TeamMemberPermissions {
        lookup: Some(&lookup),
        tables: None,
        access: Some(&access),
        available_teams: &invalid,
    };
    let error = broken
        .read("t1", &plain_user("stranger"))
        .await
        .unwrap_err();
    assert_eq!(error.status(), 500);
    assert!(matches!(
        error,
        MemberWriteError::Internal(InternalFailure::AvailableTeams(_))
    ));

    let empty = FakeLookup {
        team: Mutex::new(None),
    };
    let missing = TeamMemberPermissions {
        lookup: Some(&empty),
        tables: None,
        access: Some(&access),
        available_teams: &absent,
    };
    let error = missing.read("t1", &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 404);
    assert_eq!(
        error.to_string(),
        "Team doesn't exist in db. Team=t1. Create team via `/team/new` call."
    );
}

#[tokio::test]
async fn null_vs_empty_permissions() {
    let lookup = FakeLookup::new(team("t1", &[], None, None));
    let absent = AvailableTeams::Absent;
    let service = TeamMemberPermissions {
        lookup: Some(&lookup),
        tables: None,
        access: None,
        available_teams: &absent,
    };
    let defaults = service.read("t1", &proxy_admin()).await.unwrap();
    assert_eq!(
        defaults.team_member_permissions,
        Some(strings(&["/key/info", "/key/health"]))
    );
    lookup.set(team("t1", &[], None, Some(&strings(&[]))));
    let empty = service.read("t1", &proxy_admin()).await.unwrap();
    assert_eq!(empty.team_member_permissions, Some(Vec::new()));
    lookup.set(team("t1", &[], None, Some(&strings(&["/key/generate"]))));
    let explicit = service.read("t1", &proxy_admin()).await.unwrap();
    assert_eq!(
        explicit.team_member_permissions,
        Some(strings(&["/key/generate"]))
    );
}

#[tokio::test]
async fn vanished_update_row() {
    let lookup = FakeLookup::new(team("t1", &[], None, None));
    let tables = FakeTables::new(&[]);
    let access = access(OrgAdmins::with_admin("nobody", "org-1"));
    let absent = AvailableTeams::Absent;
    let service = TeamMemberPermissions {
        lookup: Some(&lookup),
        tables: Some(&tables),
        access: Some(&access),
        available_teams: &absent,
    };
    let request =
        permission_update(r#"{"team_id":"t1","team_member_permissions":["/key/generate"]}"#);
    let error = service.update(&request, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 404);
    assert_eq!(error.to_string(), "Team not found, passed team_id=t1");
    assert!(tables.written().is_empty());
}

#[tokio::test]
async fn empty_permissions_precedes_target_check() {
    let tables = FakeTables::new(&[("t1", None)]);
    let service = BulkTeamMemberPermissions {
        tables: Some(&tables),
    };
    let request = bulk_permission_update(r#"{"permissions":[]}"#);
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.message, "No permissions provided");
    assert_eq!(response.teams_updated, 0);
    assert_eq!(response.permissions_appended, None);
    assert!(tables.page_calls.lock().unwrap().is_empty());

    let both =
        bulk_permission_update(r#"{"permissions":[],"team_ids":["t1"],"apply_to_all_teams":true}"#);
    let response = service.run(&both, &proxy_admin()).await.unwrap();
    assert_eq!(response.message, "No permissions provided");
    assert_eq!(response.permissions_appended, None);

    let error = service.run(&request, &plain_user("u1")).await.unwrap_err();
    assert_eq!(error.status(), 403);
    assert_eq!(
        error.to_string(),
        "Only proxy admins can bulk-update team permissions"
    );
}

#[tokio::test]
async fn exclusive_target_modes() {
    let tables = FakeTables::new(&[("t1", None)]);
    tables.queue_pages(vec![vec![row("t1", None)]]);
    let service = BulkTeamMemberPermissions {
        tables: Some(&tables),
    };
    let neither = bulk_permission_update(r#"{"permissions":["/key/generate"]}"#);
    let error = service.run(&neither, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(
        error.to_string(),
        "Must provide team_ids or set apply_to_all_teams=true"
    );

    let both = bulk_permission_update(
        r#"{"permissions":["/key/generate"],"team_ids":["t1"],"apply_to_all_teams":true}"#,
    );
    let error = service.run(&both, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(
        error.to_string(),
        "Cannot set both apply_to_all_teams=true and team_ids"
    );

    let empty_ids = bulk_permission_update(
        r#"{"permissions":["/key/generate"],"team_ids":[],"apply_to_all_teams":false}"#,
    );
    let error = service.run(&empty_ids, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(
        error.to_string(),
        "Must provide team_ids or set apply_to_all_teams=true"
    );

    let all = bulk_permission_update(
        r#"{"permissions":["/key/generate"],"team_ids":[],"apply_to_all_teams":true}"#,
    );
    let response = service.run(&all, &proxy_admin()).await.unwrap();
    assert_eq!(response.teams_updated, 1);
    assert_eq!(
        response.permissions_appended,
        Some(strings(&["/key/generate"]))
    );
    assert_eq!(*tables.page_calls.lock().unwrap(), vec![(None, 500)]);
}

#[tokio::test]
async fn missing_ids_before_write() {
    let tables = FakeTables::new(&[("t1", None)]);
    let service = BulkTeamMemberPermissions {
        tables: Some(&tables),
    };
    let request =
        bulk_permission_update(r#"{"permissions":["/key/generate"],"team_ids":["t1","t3","t2"]}"#);
    let error = service.run(&request, &proxy_admin()).await.unwrap_err();
    assert_eq!(error.status(), 404);
    assert_eq!(error.to_string(), "Team(s) not found: ['t2', 't3']");
    assert!(tables.written().is_empty());
}

#[tokio::test]
async fn merge_sorted_changed_only() {
    let tables = FakeTables::new(&[
        ("t1", Some(&["/key/health", "/key/generate"])),
        ("t2", None),
    ]);
    let service = BulkTeamMemberPermissions {
        tables: Some(&tables),
    };
    let request = bulk_permission_update(
        r#"{"permissions":["/key/generate","/key/health"],"team_ids":["t1","t2"]}"#,
    );
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.teams_updated, 1);
    assert_eq!(
        response.permissions_appended,
        Some(strings(&["/key/generate", "/key/health"]))
    );
    assert_eq!(
        tables.written(),
        vec![TeamPermissionUpdate {
            team_id: String::from("t2"),
            permissions: strings(&["/key/generate", "/key/health"]),
        }]
    );
}

#[tokio::test]
async fn zero_change_merge_updates_nothing() {
    let tables = FakeTables::new(&[
        ("t1", Some(&["/key/generate"])),
        ("t2", Some(&["/key/generate", "/key/health"])),
    ]);
    let service = BulkTeamMemberPermissions {
        tables: Some(&tables),
    };
    let request =
        bulk_permission_update(r#"{"permissions":["/key/generate"],"team_ids":["t1","t2"]}"#);
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.message, "Team permissions updated successfully");
    assert_eq!(response.teams_updated, 0);
    assert_eq!(
        response.permissions_appended,
        Some(strings(&["/key/generate"]))
    );
    assert!(tables.written().is_empty());
}

#[tokio::test]
async fn original_append_echo() {
    let tables = FakeTables::new(&[("t1", None)]);
    let service = BulkTeamMemberPermissions {
        tables: Some(&tables),
    };
    let request = bulk_permission_update(
        r#"{"permissions":["/key/health","/key/generate","/key/health"],"team_ids":["t1"]}"#,
    );
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.message, "Team permissions updated successfully");
    assert_eq!(response.teams_updated, 1);
    assert_eq!(
        response.permissions_appended,
        Some(strings(&["/key/health", "/key/generate", "/key/health"]))
    );
    assert_eq!(
        tables.written(),
        vec![TeamPermissionUpdate {
            team_id: String::from("t1"),
            permissions: strings(&["/key/generate", "/key/health"]),
        }]
    );
}

#[tokio::test]
async fn all_team_cursor_500() {
    let tables = FakeTables::new(&[]);
    let first: Vec<TeamPermissionRow> = (0..500_usize)
        .map(|index| row(&format!("team-{index:04}"), None))
        .collect();
    tables.queue_pages(vec![first, vec![row("team-0500", None)]]);
    let service = BulkTeamMemberPermissions {
        tables: Some(&tables),
    };
    let request =
        bulk_permission_update(r#"{"permissions":["/key/generate"],"apply_to_all_teams":true}"#);
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.teams_updated, 501);
    assert_eq!(
        *tables.page_calls.lock().unwrap(),
        vec![(None, 500), (Some(String::from("team-0499")), 500)]
    );
    assert_eq!(
        tables
            .writes
            .lock()
            .unwrap()
            .iter()
            .map(Vec::len)
            .collect::<Vec<usize>>(),
        vec![500, 1]
    );

    let exact = FakeTables::new(&[]);
    let page: Vec<TeamPermissionRow> = (0..500_usize)
        .map(|index| row(&format!("team-{index:04}"), None))
        .collect();
    exact.queue_pages(vec![page, Vec::new()]);
    let service = BulkTeamMemberPermissions {
        tables: Some(&exact),
    };
    let response = service.run(&request, &proxy_admin()).await.unwrap();
    assert_eq!(response.teams_updated, 500);
    assert_eq!(
        *exact.page_calls.lock().unwrap(),
        vec![(None, 500), (Some(String::from("team-0499")), 500)]
    );
    assert_eq!(exact.writes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn bulk_failure_preserves_writes() {
    postgres::bulk_failure_preserves_writes().await;
}

#[tokio::test]
async fn write_scope_and_exact_list() {
    postgres::write_scope_and_exact_list().await;
}

#[tokio::test]
async fn later_page_failure_preserves_batch() {
    postgres::later_page_failure_preserves_batch().await;
}

#[tokio::test]
async fn specific_teams_append() {
    postgres::specific_teams_append().await;
}
