use betterlite_db::member_removal_identity::identity::MemberIdentity;
use betterlite_db::team_rows::member::Member;

use super::fixtures::events::EventLogAccess as _;
use super::fixtures::harness::fixture;
use super::fixtures::rows::{identity, membership};
use super::{admin_member, email_member, user_member};
use crate::team_member_budgets::backfill::{
    backfill_team_member_budget_entries, backfilled_message, populated_message,
};
use crate::team_member_budgets::input::RosterMember;

fn roster_of(members: &[Member]) -> Vec<RosterMember<'_>> {
    members.iter().map(RosterMember::Typed).collect()
}

#[tokio::test]
async fn backfill_roster() {
    let fixture = fixture();
    fixture
        .backfill
        .seed(membership("t1", "u1", Some("old"), None));
    fixture
        .backfill
        .seed(membership("t1", "nonroster", None, None));
    // role does not matter: every roster member with a user_id gets a default budget
    let members = [
        user_member("u1"),
        admin_member("u2"),
        email_member("x@example.com"),
    ];
    backfill_team_member_budget_entries(&fixture.backfill, "t1", &roster_of(&members), "b1")
        .await
        .unwrap();

    assert_eq!(
        fixture.backfill.budget_of("t1", "u1").as_deref(),
        Some("old")
    );
    assert_eq!(
        fixture.backfill.budget_of("t1", "u2").as_deref(),
        Some("b1")
    );
    assert_eq!(
        fixture.backfill.budget_of("t1", "nonroster").as_deref(),
        Some("b1")
    );
    assert_eq!(
        fixture.backfill.create_calls(),
        vec![(vec!["u2".to_owned()], "b1".to_owned())]
    );
    assert_eq!(
        fixture.log.events(),
        vec!["backfill-read:t1", "create_missing:t1:u2", "heal:t1:b1",]
    );
}

#[tokio::test]
async fn empty_roster_no_read() {
    let fixture = fixture();
    fixture.backfill.seed(membership("t1", "u1", None, None));
    backfill_team_member_budget_entries(&fixture.backfill, "t1", &[], "b1")
        .await
        .unwrap();

    assert!(fixture.log.events().is_empty());
    assert!(fixture.backfill.create_calls().is_empty());
    assert!(fixture.backfill.heal_calls().is_empty());
    assert_eq!(fixture.backfill.budget_of("t1", "u1"), None);
}

#[tokio::test]
async fn backfill_raw_member() {
    let fixture = fixture();
    let raw_id = identity("r1");
    let raw_email = MemberIdentity {
        user_id: None,
        user_email: Some("raw@example.com".to_owned()),
    };
    let roster = [RosterMember::Raw(&raw_id), RosterMember::Raw(&raw_email)];
    backfill_team_member_budget_entries(&fixture.backfill, "t1", &roster, "b1")
        .await
        .unwrap();

    assert_eq!(
        fixture.backfill.create_calls(),
        vec![(vec!["r1".to_owned()], "b1".to_owned())]
    );
    assert_eq!(
        fixture.backfill.budget_of("t1", "r1").as_deref(),
        Some("b1")
    );
}

#[tokio::test]
async fn duplicate_insert_skipped() {
    let fixture = fixture();
    let members = [user_member("u1"), user_member("u1"), user_member("u2")];
    backfill_team_member_budget_entries(&fixture.backfill, "t1", &roster_of(&members), "b1")
        .await
        .unwrap();

    assert_eq!(
        fixture.backfill.create_calls(),
        vec![(
            vec!["u1".to_owned(), "u1".to_owned(), "u2".to_owned()],
            "b1".to_owned()
        )]
    );
    assert_eq!(fixture.backfill.rows().len(), 2);
    assert_eq!(
        fixture.backfill.users_with_budget("t1", "b1"),
        vec!["u1".to_owned(), "u2".to_owned()]
    );
}

#[tokio::test]
async fn heal_nonroster_nulls() {
    let fixture = fixture();
    fixture.backfill.seed(membership("t1", "u1", None, None));
    fixture.backfill.seed(membership("t1", "u3", None, None));
    fixture
        .backfill
        .seed(membership("t1", "u4", Some("override"), None));
    fixture.backfill.seed(membership("t2", "u9", None, None));
    let members = [user_member("u1"), user_member("u4")];
    backfill_team_member_budget_entries(&fixture.backfill, "t1", &roster_of(&members), "b1")
        .await
        .unwrap();

    assert_eq!(
        fixture.backfill.budget_of("t1", "u1").as_deref(),
        Some("b1")
    );
    assert_eq!(
        fixture.backfill.budget_of("t1", "u3").as_deref(),
        Some("b1")
    );
    assert_eq!(
        fixture.backfill.budget_of("t1", "u4").as_deref(),
        Some("override")
    );
    assert_eq!(fixture.backfill.budget_of("t2", "u9"), None);
}

#[tokio::test]
async fn old_default_preserved() {
    let fixture = fixture();
    fixture
        .backfill
        .seed(membership("t1", "u1", Some("old-default"), None));
    let members = [user_member("u1")];
    backfill_team_member_budget_entries(&fixture.backfill, "t1", &roster_of(&members), "b2")
        .await
        .unwrap();

    assert!(fixture.backfill.create_calls().is_empty());
    assert_eq!(
        fixture.backfill.heal_calls(),
        vec![("t1".to_owned(), "b2".to_owned())]
    );
    assert_eq!(
        fixture.backfill.budget_of("t1", "u1").as_deref(),
        Some("old-default")
    );
}

#[test]
fn healed_rows_logged() {
    assert!(populated_message(1, "t1", "b1").is_some());
    assert!(populated_message(0, "t1", "b1").is_none());
}

#[test]
fn sanitized_backfill_log() {
    assert_eq!(
        backfilled_message(2, "team\nx", "bud\rget"),
        "Backfilled 2 team_memberships for team teamx with budget budget"
    );
    assert_eq!(
        populated_message(3, "t\n", "b\r").as_deref(),
        Some("Populated budget_id on 3 existing team_memberships for team t with budget b")
    );
    assert_eq!(
        backfilled_message(0, "t1", "b1"),
        "Backfilled 0 team_memberships for team t1 with budget b1"
    );
}
