#![cfg(test)]

mod postgres;
mod support;
mod transaction;

use std::collections::BTreeSet;

use betterlite_db::team_rows::member::{Member, MemberRole};
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::member_identity::identity::{member_already_in_team, resolve_member_identity};
use crate::member_identity::populate::populate_member_identity;
use crate::member_identity::process::{MemberWriteContext, process_team_members};
use crate::member_identity::provisioning::{
    check_member_provisioning, existing_member_user_ids, pre_existing_user_ids,
};
use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};

use self::support::writes::{BudgetRecord, FakeWrites, RecordingBudget, WriteCall};
use self::support::{FakeIdentityTables, IdentityCall, auth, member, settings, team, user};

fn assert_member(resolved: &Member, user_id: Option<&str>, user_email: Option<&str>) {
    assert_eq!(resolved.base.user_id.as_deref(), user_id);
    assert_eq!(resolved.base.user_email.as_deref(), user_email);
}

fn request(
    members: OneOrMany<Member>,
    allowed_models: Option<Vec<String>>,
) -> TeamMemberAddRequest {
    TeamMemberAddRequest {
        member: members,
        team_id: "team-1".to_owned(),
        max_budget_in_team: None,
        budget_duration: None,
        allowed_models,
    }
}

async fn run_add(
    team_row: &LiteLLMTeamTable,
    allowed_models: Option<Vec<String>>,
) -> Vec<BudgetRecord> {
    let writes = FakeWrites::default();
    let budget = RecordingBudget::resolving(None);
    let member_settings = settings();
    let caller = auth(&[("user_id", "admin"), ("user_role", "proxy_admin")]);
    let add = request(OneOrMany::One(member(Some("u1"), None)), allowed_models);
    let context = MemberWriteContext {
        settings: &member_settings,
        params: None,
        tables: &writes,
        budget: &budget,
    };
    process_team_members(&add, team_row, &caller, "admin-name", &context)
        .await
        .unwrap();
    budget.calls()
}

#[test]
fn roster_fills_each_identity() {
    let updated_users = vec![
        user("u1", Some("a@example.com")),
        user("u2", None),
        user("u3", Some("")),
    ];
    let by_email = resolve_member_identity(&member(None, Some("a@example.com")), &updated_users);
    assert_member(&by_email, Some("u1"), Some("a@example.com"));
    let by_id = resolve_member_identity(&member(Some("u1"), None), &updated_users);
    assert_member(&by_id, Some("u1"), Some("a@example.com"));
    let id_without_email = resolve_member_identity(&member(Some("u2"), None), &updated_users);
    assert_member(&id_without_email, Some("u2"), None);
    let id_with_empty_email = resolve_member_identity(&member(Some("u3"), None), &updated_users);
    assert_member(&id_with_empty_email, Some("u3"), Some(""));
    let empty_id_with_email =
        resolve_member_identity(&member(Some(""), Some("a@example.com")), &updated_users);
    assert_member(&empty_id_with_email, Some("u1"), Some("a@example.com"));
    let empty_id_only = resolve_member_identity(&member(Some(""), None), &updated_users);
    assert_member(&empty_id_only, None, None);
    let empty_email_only = resolve_member_identity(&member(None, Some("")), &updated_users);
    assert_member(&empty_email_only, Some("u3"), Some(""));
    let empty_email_with_id =
        resolve_member_identity(&member(Some("u1"), Some("")), &updated_users);
    assert_member(&empty_email_with_id, Some("u1"), Some("a@example.com"));
    let unknown_email =
        resolve_member_identity(&member(None, Some("missing@example.com")), &updated_users);
    assert_member(&unknown_email, None, Some("missing@example.com"));
}

#[test]
fn supplied_identity_retained() {
    let updated_users = vec![user("u1", Some("stored@example.com"))];
    let mut supplied_both = member(Some("u1"), Some("caller@example.com"));
    supplied_both.role = MemberRole::Admin;
    let retained = resolve_member_identity(&supplied_both, &updated_users);
    assert_member(&retained, Some("u1"), Some("caller@example.com"));
    assert_eq!(retained.role, MemberRole::Admin);
    let supplied_unmatched = member(Some("u9"), Some("kept@example.com"));
    let kept_unmatched = resolve_member_identity(&supplied_unmatched, &updated_users);
    assert_member(&kept_unmatched, Some("u9"), Some("kept@example.com"));
}

#[test]
fn existing_id_or_email_skipped() {
    let roster = vec![
        member(Some("u1"), Some("a@example.com")),
        member(Some(""), None),
    ];
    assert!(member_already_in_team(&member(Some("u1"), None), &roster));
    assert!(member_already_in_team(
        &member(None, Some("a@example.com")),
        &roster
    ));
    assert!(!member_already_in_team(&member(Some("U1"), None), &roster));
    assert!(!member_already_in_team(
        &member(None, Some("A@example.com")),
        &roster
    ));
    assert!(member_already_in_team(&member(Some(""), None), &roster));
    assert!(!member_already_in_team(
        &member(Some("u2"), Some("b@example.com")),
        &roster
    ));
    assert!(!member_already_in_team(&member(None, Some("")), &roster));
    assert!(!member_already_in_team(&member(None, None), &roster));
}

#[tokio::test]
async fn supplied_ids_one_sorted_query() {
    let tables = FakeIdentityTables::with_users(vec![user("a", None), user("b", None)]);
    let members = vec![
        member(Some("b"), None),
        member(Some("a"), None),
        member(Some("a"), None),
        member(None, Some("c@example.com")),
        member(Some(""), None),
    ];
    let existing = existing_member_user_ids(&members, &tables).await.unwrap();
    assert_eq!(existing, BTreeSet::from(["a".to_owned(), "b".to_owned()]));
    assert_eq!(
        tables.calls(),
        vec![IdentityCall::UsersByIds(vec![
            String::new(),
            "a".to_owned(),
            "b".to_owned(),
        ])]
    );
}

#[tokio::test]
async fn no_ids_no_query() {
    let tables = FakeIdentityTables::default();
    let members = vec![
        member(None, Some("a@example.com")),
        member(None, Some("b@example.com")),
    ];
    let existing = existing_member_user_ids(&members, &tables).await.unwrap();
    assert!(existing.is_empty());
    assert!(tables.calls().is_empty());
}

#[test]
fn populated_ids_count_as_existing() {
    let members = vec![
        member(Some("supplied"), None),
        member(Some("populated"), None),
        member(None, Some("email@example.com")),
    ];
    let supplied = BTreeSet::from(["supplied".to_owned()]);
    let existing = BTreeSet::from(["supplied".to_owned()]);
    let pre_existing = pre_existing_user_ids(&members, &supplied, &existing);
    assert_eq!(
        pre_existing,
        BTreeSet::from(["populated".to_owned(), "supplied".to_owned()])
    );
}

#[test]
fn admin_can_provision() {
    let members = vec![member(Some("new-user"), None)];
    let caller = auth(&[("user_id", "admin"), ("user_role", "proxy_admin")]);
    check_member_provisioning(&members, &BTreeSet::new(), &caller).unwrap();
}

#[test]
fn nonadmin_unknown_ids_403() {
    let members = vec![member(Some("known"), None), member(Some("new-user"), None)];
    let existing = BTreeSet::from(["known".to_owned()]);
    let caller = auth(&[("user_role", "internal_user")]);
    let error = check_member_provisioning(&members, &existing, &caller).unwrap_err();
    assert_eq!(error.status(), 403);
    assert_eq!(
        error.to_string(),
        "Only proxy admins can add a user_id that does not exist yet: new-user. \
         Add the member by user_email to invite a new user, or ask a proxy admin to create the user first."
    );
}

#[test]
fn ten_unknown_ids_and_remainder() {
    let ids: Vec<String> = (0..12_u32).map(|index| format!("u{index}")).collect();
    let members: Vec<Member> = ids
        .iter()
        .map(|user_id| member(Some(user_id.as_str()), None))
        .collect();
    let caller = auth(&[("user_role", "internal_user")]);
    let error = check_member_provisioning(&members, &BTreeSet::new(), &caller).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Only proxy admins can add a user_id that does not exist yet: \
         u0, u1, u2, u3, u4, u5, u6, u7, u8, u9 and 2 more. \
         Add the member by user_email to invite a new user, or ask a proxy admin to create the user first."
    );
    let first_ten: Vec<Member> = ids[..10]
        .iter()
        .map(|user_id| member(Some(user_id.as_str()), None))
        .collect();
    let ten_error = check_member_provisioning(&first_ten, &BTreeSet::new(), &caller).unwrap_err();
    assert!(ten_error.to_string().contains("u8, u9. Add the member"));
    assert!(!ten_error.to_string().contains("more"));
}

#[tokio::test]
async fn explicit_empty_models() {
    let defaults = vec!["team-model".to_owned()];
    let team_row = team("team-1", &[], Some(&defaults), None);
    let calls = run_add(&team_row, Some(Vec::new())).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].allowed_models, Some(Vec::new()));
}

#[tokio::test]
async fn default_member_models() {
    let defaults = vec!["team-model".to_owned()];
    let team_row = team("team-1", &[], Some(&defaults), None);
    let calls = run_add(&team_row, None).await;
    assert_eq!(calls[0].allowed_models, Some(defaults));
    let empty_defaults: Vec<String> = Vec::new();
    let empty_team = team("team-1", &[], Some(&empty_defaults), None);
    let empty_calls = run_add(&empty_team, None).await;
    assert_eq!(empty_calls[0].allowed_models, None);
}

#[tokio::test]
async fn member_results_in_order() {
    let writes = FakeWrites::default();
    let budget = RecordingBudget::resolving(None);
    let roster = vec![member(Some("u2"), None)];
    let team_row = team("team-1", &roster, None, None);
    let member_settings = settings();
    let context = MemberWriteContext {
        settings: &member_settings,
        params: None,
        tables: &writes,
        budget: &budget,
    };
    let caller = auth(&[("user_id", "admin"), ("user_role", "proxy_admin")]);
    let add = request(
        OneOrMany::Many(vec![
            member(Some("u1"), None),
            member(Some("u2"), None),
            member(Some("u3"), None),
        ]),
        None,
    );
    let processed = process_team_members(&add, &team_row, &caller, "admin-name", &context)
        .await
        .unwrap();
    let user_ids: Vec<&str> = processed
        .users
        .iter()
        .map(|row| row.user_id.as_str())
        .collect();
    assert_eq!(user_ids, vec!["u1", "u3"]);
    let membership_ids: Vec<&str> = processed
        .memberships
        .iter()
        .map(|row| row.user_id.as_str())
        .collect();
    assert_eq!(membership_ids, vec!["u1", "u3"]);
}

#[tokio::test]
async fn failed_add_500_partial_writes() {
    let writes = FakeWrites::failing_email("dup@example.com");
    let budget = RecordingBudget::resolving(None);
    let team_row = team("team-1", &[], None, None);
    let member_settings = settings();
    let context = MemberWriteContext {
        settings: &member_settings,
        params: None,
        tables: &writes,
        budget: &budget,
    };
    let caller = auth(&[("user_id", "admin"), ("user_role", "proxy_admin")]);
    let add = request(
        OneOrMany::Many(vec![
            member(Some("u1"), None),
            member(None, Some("dup@example.com")),
        ]),
        None,
    );
    let error = process_team_members(&add, &team_row, &caller, "admin-name", &context)
        .await
        .unwrap_err();
    assert_eq!(error.status(), 500);
    let message = error.to_string();
    assert!(message.contains("Unable to add user - dup@example.com, to team - team-1"));
    assert!(message.contains("Multiple users"));
    let calls = writes.calls();
    assert!(calls.contains(&WriteCall::UpsertUser("u1".to_owned())));
    assert!(calls.contains(&WriteCall::FindUsersByEmail("dup@example.com".to_owned())));
    assert!(calls.contains(&WriteCall::UpsertMembership {
        user_id: "u1".to_owned(),
        team_id: "team-1".to_owned(),
        budget_id: None,
    }));
}

#[tokio::test]
async fn missing_identity_400() {
    let tables = FakeIdentityTables::default();
    let error = populate_member_identity(&member(None, None), &tables)
        .await
        .unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(
        error.to_string(),
        "Either user_id or user_email must be provided"
    );
    assert!(tables.calls().is_empty());
}

#[tokio::test]
async fn both_identity_unknown() {
    Box::pin(postgres::both_identity_unknown()).await;
}

#[tokio::test]
async fn both_identity_match() {
    Box::pin(postgres::both_identity_match()).await;
}

#[tokio::test]
async fn both_identity_mismatch() {
    Box::pin(postgres::both_identity_mismatch()).await;
}

#[tokio::test]
async fn duplicate_email_400() {
    Box::pin(postgres::duplicate_email_400()).await;
}

#[tokio::test]
async fn email_exact_match() {
    Box::pin(postgres::email_exact_match()).await;
}

#[tokio::test]
async fn email_insensitive_first_match() {
    Box::pin(postgres::email_insensitive_first_match()).await;
}

#[tokio::test]
async fn email_unknown_unchanged() {
    Box::pin(postgres::email_unknown_unchanged()).await;
}

#[tokio::test]
async fn id_fills_email() {
    Box::pin(postgres::id_fills_email()).await;
}

#[tokio::test]
async fn id_unknown_unchanged() {
    Box::pin(postgres::id_unknown_unchanged()).await;
}

#[tokio::test]
async fn ids_resolved_from_postgres() {
    Box::pin(postgres::ids_resolved_from_postgres()).await;
}

#[tokio::test]
async fn same_transaction_and_budget_arguments() {
    Box::pin(transaction::same_transaction_and_budget_arguments()).await;
}
