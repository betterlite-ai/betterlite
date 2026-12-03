#![cfg(test)]
use crate::access::BudgetState;
use crate::access::tests::support::{access, admitted, auth, team};
use rstest::rstest;

#[rstest]
#[case::live(true, Some("human"), true, true, None, BudgetState::Ok, true)]
#[case::no_db(false, Some("human"), true, true, None, BudgetState::Ok, false)]
#[case::no_user(true, None, true, true, None, BudgetState::Ok, false)]
#[case::missing(true, Some("human"), false, true, None, BudgetState::Ok, false)]
#[case::not_member(true, Some("human"), true, false, None, BudgetState::Ok, false)]
#[case::read_fault(true, Some("human"), true, true, Some("team"), BudgetState::Ok, false)]
#[case::exceeded(true, Some("human"), true, true, None, BudgetState::Exceeded, false)]
#[case::failed(true, Some("human"), true, true, None, BudgetState::Failed("failed".to_owned()), false)]
#[case::budget_fault(
    true,
    Some("human"),
    true,
    true,
    Some("budget"),
    BudgetState::Ok,
    false
)]
#[tokio::test]
async fn only_live_members_in_budget_count(
    #[case] database: bool,
    #[case] user: Option<&str>,
    #[case] exists: bool,
    #[case] member: bool,
    #[case] fault: Option<&str>,
    #[case] budget: BudgetState,
    #[case] expected: bool,
) {
    let resolver = access();
    let mut row = team("team");
    if !member {
        row.member_user_ids.clear();
    }
    {
        let mut state = resolver.reads.0.lock().unwrap();
        state.database = database;
        if exists {
            state.teams.insert("team".to_owned(), row);
        }
        state.fault = fault.map(str::to_owned);
        state.budget.insert("team".to_owned(), budget);
    }
    let key = auth(&serde_json::json!({"user_id":user}).to_string());
    assert_eq!(resolver.roster_team("team", &key).await.is_some(), expected);
}

#[tokio::test]
async fn fresh_roster_reads_and_org_fallback() {
    let resolver = access();
    let mut row = team("team");
    row.organization_id = None;
    resolver
        .reads
        .0
        .lock()
        .unwrap()
        .teams
        .insert("team".to_owned(), row);
    assert!(
        resolver
            .roster_team("team", &admitted(true).await)
            .await
            .is_some()
    );
    assert_eq!(
        resolver.reads.0.lock().unwrap().calls,
        ["team:team:true", "budget:team:Some(\"home\")"]
    );
}
