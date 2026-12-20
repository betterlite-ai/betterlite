#![cfg(test)]

use std::collections::BTreeSet;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::{Member, MemberRole};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::values::Amount;
use rust_decimal::Decimal;

use self::fixtures::rows::member;
use crate::team_member_budgets::backfill::backfill_team_member_budget_entries;
use crate::team_member_budgets::error::{MembershipDatabaseError, TeamMemberBudgetError};
use crate::team_member_budgets::input::RosterMember;
use crate::team_member_budgets::ports::{MemberBudgetTeamSource as _, TeamMembershipBackfill as _};
use crate::team_member_budgets::postgres::PostgresMemberBudgetTables;

mod backfill;
mod bulk;
mod create;
mod fixtures;
mod postgres_support;
mod projection;
mod pure;
mod upsert;

fn amount(value: i64) -> Amount {
    Amount(Decimal::from(value))
}

fn user_member(user_id: &str) -> Member {
    member(Some(user_id), None, MemberRole::User)
}

fn admin_member(user_id: &str) -> Member {
    member(Some(user_id), None, MemberRole::Admin)
}

fn email_member(user_email: &str) -> Member {
    member(None, Some(user_email), MemberRole::User)
}

fn supplied(fields: &[&str]) -> BTreeSet<String> {
    fields.iter().map(|field| (*field).to_owned()).collect()
}

async fn seed_pinned_rows(harness: &postgres_support::Harness) {
    harness
        .seed_team(
            "team-1",
            r#"[{"user_id":"u1","role":"user"},{"user_id":"u2","role":"user"}]"#,
            r#"{"team_member_budget_id":"default-1"}"#,
        )
        .await;
    harness.seed_budget("default-1").await;
    harness.seed_budget("old-default").await;
    harness.seed_membership("team-1", "u1", None).await;
    harness.seed_membership("team-1", "u3", None).await;
    harness
        .seed_membership("team-1", "u4", Some("old-default"))
        .await;
    harness.seed_membership("team-2", "u9", None).await;
}

async fn assert_pinned_rows(harness: &postgres_support::Harness) {
    for (team_id, user_id, budget_id) in [
        ("team-1", "u1", Some("default-1")),
        ("team-1", "u2", Some("default-1")),
        ("team-1", "u3", Some("default-1")),
        ("team-1", "u4", Some("old-default")),
        ("team-2", "u9", None),
    ] {
        assert_eq!(
            harness.budget_id(team_id, user_id).await.as_deref(),
            budget_id
        );
    }
    assert_eq!(
        harness.spend("team-1", "u1").await.to_bits(),
        0.0_f64.to_bits()
    );
    assert_eq!(
        harness.spend("team-1", "u2").await.to_bits(),
        0.0_f64.to_bits()
    );
}

async fn assert_seeded_rows(tables: &PostgresMemberBudgetTables) -> LiteLLMTeamTable {
    let team = tables
        .find_team("team-1")
        .await
        .unwrap()
        .expect("the seeded team");
    assert_eq!(team.fields.base.team_id, "team-1");
    assert_eq!(team.fields.base.members_with_roles.len(), 2);
    let metadata = team.fields.base.metadata.as_ref().expect("team metadata");
    assert_eq!(
        metadata.get("team_member_budget_id"),
        Some(&JsonData::String("default-1".to_owned()))
    );

    let mut memberships: Vec<(String, Option<String>)> = tables
        .memberships("team-1")
        .await
        .unwrap()
        .into_iter()
        .map(|membership| (membership.user_id, membership.budget_id))
        .collect();
    memberships.sort();
    assert_eq!(
        memberships,
        vec![
            ("u1".to_owned(), None),
            ("u3".to_owned(), None),
            ("u4".to_owned(), Some("old-default".to_owned())),
        ]
    );
    team
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let harness = postgres_support::Harness::open().await;
    seed_pinned_rows(&harness).await;
    let tables = harness.tables();
    let team = assert_seeded_rows(&tables).await;

    let members = team.fields.base.members_with_roles;
    let roster: Vec<RosterMember<'_>> = members.iter().map(RosterMember::Typed).collect();
    backfill_team_member_budget_entries(&tables, "team-1", &roster, "default-1")
        .await
        .unwrap();

    assert_pinned_rows(&harness).await;
    harness.close().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    let harness = postgres_support::Harness::open().await;
    harness
        .seed_team(
            "team-1",
            r#"[{"user_id":"u1","role":"user"},{"user_id":"u2","role":"user"}]"#,
            r#"{"team_member_budget_id":"default-1"}"#,
        )
        .await;
    harness.seed_budget("default-1").await;
    harness.seed_membership("team-1", "u1", None).await;
    harness.fail_membership_updates().await;
    harness.mark_failure().await;

    let tables = harness.tables();
    let members = [user_member("u1"), user_member("u2")];
    let roster: Vec<RosterMember<'_>> = members.iter().map(RosterMember::Typed).collect();
    let result = backfill_team_member_budget_entries(&tables, "team-1", &roster, "default-1").await;

    let failure = result.unwrap_err();
    assert!(matches!(
        failure,
        TeamMemberBudgetError::Database(MembershipDatabaseError::Query(_))
    ));
    assert_eq!(
        harness.budget_id("team-1", "u2").await.as_deref(),
        Some("default-1")
    );
    assert_eq!(harness.budget_id("team-1", "u1").await, None);
    harness.close().await;
}
