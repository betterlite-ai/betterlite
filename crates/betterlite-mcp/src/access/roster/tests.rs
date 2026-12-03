#![cfg(test)]
use crate::access::BudgetState;
use crate::access::tests::support::{access, admitted, auth, team};
use rstest::rstest;

#[rstest]
#[case::live((true, true, true), Some("human"), None, BudgetState::Ok, true)]
#[case::no_db((false, true, true), Some("human"), None, BudgetState::Ok, false)]
#[case::no_user((true, true, true), None, None, BudgetState::Ok, false)]
#[case::missing((true, false, true), Some("human"), None, BudgetState::Ok, false)]
#[case::not_member((true, true, false), Some("human"), None, BudgetState::Ok, false)]
#[case::read_fault((true, true, true), Some("human"), Some("team"), BudgetState::Ok, false)]
#[case::exceeded((true, true, true), Some("human"), None, BudgetState::Exceeded, false)]
#[case::failed((true, true, true), Some("human"), None, BudgetState::Failed("failed".to_owned()), false)]
#[case::budget_fault(
    (true, true, true),
    Some("human"),
    Some("budget"),
    BudgetState::Ok,
    false
)]
#[tokio::test]
async fn only_live_members_in_budget_count(
    #[case] presence: (bool, bool, bool),
    #[case] user: Option<&str>,
    #[case] fault: Option<&str>,
    #[case] budget: BudgetState,
    #[case] expected: bool,
) {
    let resolver = access();
    let (database, exists, member) = presence;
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
        state.budget.insert("team".to_owned(), budget)
    };
    let key = auth(&format!(
        r#"{{"user_id":{}}}"#,
        serde_json::to_string(&user).unwrap()
    ));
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
