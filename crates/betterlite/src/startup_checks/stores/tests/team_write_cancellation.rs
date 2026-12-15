use crate::startup_checks::stores::tests::support::{
    Case, admin_token, memory_caches, query_decimal,
};
use crate::startup_checks::stores::tests::team::{
    SEED_EXISTING_TEAM_BUDGET_SQL, SEED_TEAM_SQL, team_budgets, team_metadata,
};
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater as _;
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use rust_decimal::Decimal;
#[tokio::test]
async fn team_budget_row_lock_failure_does_not_apply_after_release() {
    let case = Case::new().await;
    case.execute(SEED_EXISTING_TEAM_BUDGET_SQL).await;
    let mut lock_client = case.store.session().await.unwrap();
    let lock = lock_client.transaction().await.unwrap();
    lock.query_one(
        r#"SELECT "budget_id" FROM "LiteLLM_BudgetTable" WHERE "budget_id" = 'team-budget-1' FOR UPDATE"#,
        &[],
    )
    .await
    .unwrap();
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.deadline_seconds = 0.05_f64;
    assert!(
        budgets
            .update_member_budget("team-1", Some(Decimal::new(40, 0)), &admin_token())
            .await
            .is_err()
    );
    lock.rollback().await.unwrap();
    assert_eq!(
        query_decimal(
            &case.store,
            r#"SELECT "max_budget"::text FROM "LiteLLM_BudgetTable" WHERE "budget_id" = 'team-budget-1'"#,
        )
        .await,
        Some(Decimal::new(25, 0))
    );
    case.close().await;
}

#[tokio::test]
async fn metadata_write_lock_failure_does_not_apply_after_release() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let mut lock_client = case.store.session().await.unwrap();
    let lock = lock_client.transaction().await.unwrap();
    lock.query_one(
        r#"SELECT "team_id" FROM "LiteLLM_TeamTable" WHERE "team_id" = 'team-1' FOR UPDATE"#,
        &[],
    )
    .await
    .unwrap();
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.deadline_seconds = 0.05_f64;
    assert!(
        budgets
            .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
            .await
            .is_err()
    );
    lock.rollback().await.unwrap();
    assert_eq!(team_metadata(&case, TEAM_MEMBER_BUDGET_ID).await, None);
    case.close().await;
}
