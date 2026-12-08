use std::sync::atomic::Ordering;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::team_rows::member::{Member, MemberRole};

use super::amount;
use super::fixtures::events::EventLogAccess as _;
use super::fixtures::harness::{Fixture, fixture};
use super::fixtures::recorders::RecordedAudit;
use super::fixtures::rows::{
    BudgetRow, Patch, TeamRow, member, member_auth, metadata, proxy_admin,
};
use crate::team_member_budgets::error::TeamMemberBudgetError;
use crate::team_request_contracts::bulk_members::{
    TeamMemberBudgetPatch, TeamMemberBudgetUpdateResult,
};
use crate::team_request_contracts::values::BudgetSource;

fn auth() -> UserAPIKeyAuth {
    proxy_admin().expect("a proxy admin key")
}

fn team(team_id: &str, members: &[Member]) -> Fixture {
    let fixture = fixture();
    fixture.teams.add(TeamRow::new(team_id, members).build());
    fixture
}

async fn run_bulk(
    fixture: &Fixture,
    team_id: &str,
    members: &[TeamMemberBudgetPatch],
    auth: &UserAPIKeyAuth,
) -> Result<Vec<TeamMemberBudgetUpdateResult>, TeamMemberBudgetError> {
    fixture
        .bulk()
        .bulk_update_team_member_budgets(team_id, members, auth)
        .await
}

#[tokio::test]
async fn shared_budget_preserved() {
    let fixture = fixture();
    fixture.teams.add(
        TeamRow::new(
            "t1",
            &[
                member(Some("u1"), None, MemberRole::User),
                member(Some("u2"), None, MemberRole::User),
            ],
        )
        .metadata(metadata(&[("team_member_budget_id", "team-default")]))
        .build(),
    );
    let shared = BudgetRow::new("team-default").max_budget(100);
    fixture.tables.join("t1", "u1", Some(&shared));
    fixture.tables.join("t1", "u2", Some(&shared));

    let members = [Patch::id("u1").max_budget(5).build()];
    let results = run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert!(results[0].success);
    assert_eq!(results[0].budget_id.as_deref(), Some("created-0"));
    assert_eq!(results[0].max_budget, Some(amount(5)));
    assert_eq!(
        fixture.tables.budget_id("t1", "u1").as_deref(),
        Some("created-0")
    );
    assert_eq!(
        fixture.tables.budget_id("t1", "u2").as_deref(),
        Some("team-default")
    );
    assert_eq!(
        fixture.tables.budget("team-default").unwrap().max_budget,
        Some(amount(100))
    );
}

#[tokio::test]
async fn bulk_invalid_member() {
    let fixture = team("t1", &[member(Some("u1"), None, MemberRole::User)]);
    fixture.tables.join("t1", "u1", None);
    let members = [
        Patch::id("ghost").max_budget(1).build(),
        Patch::id("u1").tpm(3).build(),
    ];
    let results = run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert_eq!(results.len(), 2);
    assert!(!results[0].success);
    assert_eq!(results[0].user_id.as_deref(), Some("ghost"));
    assert_eq!(results[0].error.as_deref(), Some("User not found in team"));
    assert!(results[0].budget_id.is_none());
    assert!(results[1].success);
    assert_eq!(results[1].user_id.as_deref(), Some("u1"));
    assert_eq!(results[1].tpm_limit, Some(3));
    assert_eq!(results[1].budget_id.as_deref(), Some("created-0"));
    assert!(
        !fixture
            .log
            .events()
            .iter()
            .any(|event| event == "upsert:ghost")
    );
}

#[tokio::test]
async fn rollback() {
    let fixture = team(
        "t1",
        &[
            member(Some("u1"), None, MemberRole::User),
            member(Some("u2"), None, MemberRole::User),
        ],
    );
    let first = BudgetRow::new("keep-1").max_budget(1);
    let second = BudgetRow::new("keep-2").max_budget(2);
    fixture.tables.join("t1", "u1", Some(&first));
    fixture.tables.join("t1", "u2", Some(&second));
    fixture.tables.fail_upsert.store(true, Ordering::Relaxed);

    let members = [
        Patch::id("u1").max_budget(5).build(),
        Patch::id("u2").max_budget(6).build(),
    ];
    let error = run_bulk(&fixture, "t1", &members, &auth())
        .await
        .unwrap_err();
    assert!(matches!(error, TeamMemberBudgetError::Database(_)));

    assert_eq!(
        fixture.tables.budget_id("t1", "u1").as_deref(),
        Some("keep-1")
    );
    assert_eq!(
        fixture.tables.budget_id("t1", "u2").as_deref(),
        Some("keep-2")
    );
    assert_eq!(
        fixture.tables.budget("keep-1").unwrap().max_budget,
        Some(amount(1))
    );
    assert!(fixture.invalidation.calls().is_empty());
    assert!(fixture.audit.entries().is_empty());
    assert!(!fixture.log.events().iter().any(|event| event == "commit"));
}

#[tokio::test]
async fn writer_roster_before_tx() {
    let fixture = fixture();
    fixture.teams.add(
        TeamRow::new(
            "t1",
            &[member(Some("u1"), Some("a@example.com"), MemberRole::User)],
        )
        .build(),
    );
    fixture.tables.join("t1", "u1", None);
    let members = [Patch::email("a@example.com").max_budget(2).build()];
    let results = run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();
    assert!(results[0].success);
    assert_eq!(results[0].user_id.as_deref(), Some("u1"));

    let events = fixture.log.events();
    let roster_read = events
        .iter()
        .position(|event| event == "team:t1")
        .expect("the team is read");
    let begin = events
        .iter()
        .position(|event| event == "begin")
        .expect("a transaction opens");
    assert!(roster_read < begin);
}

#[tokio::test]
async fn team_missing_problem() {
    let fixture = fixture();
    let error = run_bulk(&fixture, "missing", &[Patch::id("u1").build()], &auth())
        .await
        .unwrap_err();
    let TeamMemberBudgetError::Problem(problem) = error else {
        panic!("a missing team is a problem");
    };
    assert_eq!(problem.0.status, 404);
    assert!(
        problem
            .0
            .detail
            .contains("Team id=missing does not exist in db")
    );
    assert_eq!(fixture.log.events(), vec!["team:missing"]);
}

fn assert_forbidden(error: TeamMemberBudgetError) {
    let TeamMemberBudgetError::Problem(problem) = error else {
        panic!("an outsider is a problem");
    };
    assert_eq!(problem.0.status, 403);
    assert!(
        problem
            .0
            .detail
            .contains("User not proxy admin OR team admin OR org admin for this team")
    );
    assert!(
        problem
            .0
            .detail
            .contains("route='/management/v1/teams/t1/members/bulk_update'")
    );
}

#[tokio::test]
async fn scope_forbidden_problem() {
    let outsider_team = team("t1", &[member(Some("outsider"), None, MemberRole::User)]);
    let outsider = member_auth("outsider").expect("a member key");
    let error = run_bulk(
        &outsider_team,
        "t1",
        &[Patch::id("outsider").build()],
        &outsider,
    )
    .await
    .unwrap_err();
    assert_forbidden(error);
    assert!(
        !outsider_team
            .log
            .events()
            .iter()
            .any(|event| event == "begin")
    );

    let admin_team = team("t1", &[member(Some("boss"), None, MemberRole::Admin)]);
    admin_team.tables.join("t1", "boss", None);
    let boss = member_auth("boss").expect("a member key");
    let results = run_bulk(
        &admin_team,
        "t1",
        &[Patch::id("boss").max_budget(1).build()],
        &boss,
    )
    .await
    .unwrap();
    assert!(results[0].success);
}

#[tokio::test]
async fn duplicate_resolved_user() {
    let fixture = team(
        "t1",
        &[
            member(Some("u1"), Some("a@example.com"), MemberRole::User),
            member(Some("u2"), None, MemberRole::User),
        ],
    );
    fixture.tables.join("t1", "u1", None);
    let members = [
        Patch::email("a@example.com").max_budget(1).build(),
        Patch::id("u1").tpm(2).build(),
    ];
    let results = run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert!(results[0].success);
    assert_eq!(results[0].user_id.as_deref(), Some("u1"));
    assert_eq!(results[0].user_email.as_deref(), Some("a@example.com"));
    assert_eq!(results[0].budget_id.as_deref(), Some("created-0"));
    assert!(!results[1].success);
    assert_eq!(results[1].user_id.as_deref(), Some("u1"));
    assert_eq!(
        results[1].error.as_deref(),
        Some("Duplicate member in request")
    );
    assert_eq!(
        fixture
            .log
            .events()
            .iter()
            .filter(|event| event.as_str() == "upsert:u1")
            .count(),
        1
    );
}

#[tokio::test]
async fn all_invalid_no_effects() {
    let fixture = team("t1", &[member(Some("u1"), None, MemberRole::User)]);
    let members = [
        Patch::id("ghost").build(),
        Patch::email("missing@example.com").build(),
    ];
    let results = run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|result| !result.success));
    assert_eq!(fixture.log.events(), vec!["team:t1"]);
    assert!(fixture.invalidation.calls().is_empty());
    assert!(fixture.audit.entries().is_empty());
}

#[tokio::test]
async fn cross_team_shared_budget() {
    let fixture = team("t1", &[member(Some("u1"), None, MemberRole::User)]);
    fixture
        .teams
        .add(TeamRow::new("t2", &[member(Some("u9"), None, MemberRole::User)]).build());
    let shared = BudgetRow::new("shared").max_budget(100);
    fixture.tables.join("t1", "u1", Some(&shared));
    fixture.tables.join("t2", "u9", Some(&shared));

    let members = [Patch::id("u1").max_budget(5).build()];
    let results = run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert!(results[0].success);
    assert_eq!(results[0].budget_id.as_deref(), Some("created-0"));
    assert_eq!(
        fixture.tables.budget_id("t2", "u9").as_deref(),
        Some("shared")
    );
    assert_eq!(
        fixture.tables.budget("shared").unwrap().max_budget,
        Some(amount(100))
    );
}

#[tokio::test]
async fn sorted_evictions() {
    let fixture = team(
        "t1",
        &[
            member(Some("u3"), None, MemberRole::User),
            member(Some("u1"), None, MemberRole::User),
            member(Some("u2"), None, MemberRole::User),
        ],
    );
    fixture.tables.join("t1", "u3", None);
    fixture.tables.join("t1", "u1", None);
    fixture.tables.join("t1", "u2", None);
    let members = [
        Patch::id("u3").max_budget(3).build(),
        Patch::id("u1").max_budget(1).build(),
        Patch::id("u2").max_budget(2).build(),
    ];
    run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert_eq!(
        fixture.invalidation.calls(),
        vec![
            ("u1".to_owned(), "t1".to_owned()),
            ("u2".to_owned(), "t1".to_owned()),
            ("u3".to_owned(), "t1".to_owned()),
        ]
    );
}

fn assert_event_order(events: &[String]) {
    let commit = events
        .iter()
        .position(|event| event == "commit")
        .expect("the transaction commits");
    let last_eviction = events
        .iter()
        .rposition(|event| event.starts_with("invalidate:"))
        .expect("both spend states are evicted");
    let audit = events
        .iter()
        .position(|event| event == "audit")
        .expect("the audit log is written");
    assert!(commit < last_eviction);
    assert!(last_eviction < audit);
    assert_eq!(events.last().map(String::as_str), Some("audit"));
}

fn assert_audit_entry(entry: &RecordedAudit) {
    assert_eq!(entry.team_id, "t1");
    assert_eq!(entry.user_id.as_deref(), Some("admin"));
    assert_eq!(entry.proxy_admin.as_deref(), Some("proxy-admin"));
    assert_eq!(entry.changed_by, None);
    assert!(!entry.before.contains("created-"));
    assert!(entry.after.contains("created-0"));
    assert!(entry.after.contains("created-1"));
}

#[tokio::test]
async fn audit_after_eviction() {
    let fixture = team(
        "t1",
        &[
            member(Some("u1"), None, MemberRole::User),
            member(Some("u2"), None, MemberRole::User),
        ],
    );
    fixture.tables.join("t1", "u1", None);
    fixture.tables.join("t1", "u2", None);
    let members = [
        Patch::id("u2").max_budget(2).build(),
        Patch::id("u1").max_budget(1).build(),
    ];
    run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert_event_order(&fixture.log.events());
    let entries = fixture.audit.entries();
    assert_eq!(entries.len(), 1);
    assert_audit_entry(&entries[0]);
}

#[tokio::test]
async fn result_order() {
    let fixture = team(
        "t1",
        &[
            member(Some("u1"), None, MemberRole::User),
            member(Some("u3"), None, MemberRole::User),
        ],
    );
    fixture.tables.join("t1", "u1", None);
    fixture.tables.join("t1", "u3", None);
    let members = [
        Patch::id("u3").max_budget(3).build(),
        Patch::id("ghost").build(),
        Patch::id("u1").max_budget(1).build(),
    ];
    let results = run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert_eq!(results.len(), 3);
    assert_eq!(results[0].user_id.as_deref(), Some("u3"));
    assert_eq!(results[0].max_budget, Some(amount(3)));
    assert!(!results[1].success);
    assert_eq!(results[1].user_id.as_deref(), Some("ghost"));
    assert_eq!(results[2].user_id.as_deref(), Some("u1"));
    assert_eq!(results[2].max_budget, Some(amount(1)));
}

#[tokio::test]
async fn duplicate_unresolved_request() {
    let fixture = team("t1", &[member(Some("u1"), None, MemberRole::User)]);
    let members = [
        Patch::id("ghost").tpm(1).build(),
        Patch::id("ghost").tpm(2).build(),
    ];
    let results = run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert!(!results[0].success);
    assert_eq!(results[0].error.as_deref(), Some("User not found in team"));
    assert!(!results[1].success);
    assert_eq!(
        results[1].error.as_deref(),
        Some("Duplicate member in request")
    );
}

#[tokio::test]
async fn bulk_default_inheritance() {
    let fixture = fixture();
    fixture.teams.add(
        TeamRow::new("t1", &[member(Some("u1"), None, MemberRole::User)])
            .metadata(metadata(&[("team_member_budget_id", "default-1")]))
            .build(),
    );
    fixture.tables.join("t1", "u1", None);
    fixture
        .tables
        .add_budget(&BudgetRow::new("default-1").max_budget(10));

    let members = [Patch::id("u1").tpm(3).build()];
    let results = run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert!(results[0].success);
    assert_eq!(results[0].max_budget, Some(amount(10)));
    assert_eq!(
        results[0].max_budget_source,
        Some(BudgetSource::TeamDefault)
    );
}

#[tokio::test]
async fn unique_budget_updated_in_place() {
    let fixture = team("t1", &[member(Some("u1"), None, MemberRole::User)]);
    let own = BudgetRow::new("own-1").max_budget(100).tpm(1);
    fixture.tables.join("t1", "u1", Some(&own));

    let members = [Patch::id("u1").max_budget(5).build()];
    let results = run_bulk(&fixture, "t1", &members, &auth()).await.unwrap();

    assert!(results[0].success);
    assert_eq!(results[0].budget_id.as_deref(), Some("own-1"));
    assert_eq!(results[0].max_budget, Some(amount(5)));
    assert_eq!(
        fixture.tables.budget_id("t1", "u1").as_deref(),
        Some("own-1")
    );
    assert_eq!(
        fixture.tables.budget("own-1").unwrap().max_budget,
        Some(amount(5))
    );
}

#[tokio::test]
async fn invalidation_failure_keeps_writes() {
    let fixture = team("t1", &[member(Some("u1"), None, MemberRole::User)]);
    fixture.tables.join("t1", "u1", None);
    fixture.invalidation.fail_next();

    let members = [Patch::id("u1").max_budget(5).build()];
    let error = run_bulk(&fixture, "t1", &members, &auth())
        .await
        .unwrap_err();
    assert!(matches!(error, TeamMemberBudgetError::Invalidation(_)));
    assert_eq!(
        fixture.tables.budget_id("t1", "u1").as_deref(),
        Some("created-0")
    );
    assert!(fixture.audit.entries().is_empty());
}
