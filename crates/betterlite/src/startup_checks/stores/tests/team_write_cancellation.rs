use crate::startup_checks::stores::tests::support::{
    Case, admin_token, memory_caches, query_decimal,
};
use crate::startup_checks::stores::tests::team::{
    SEED_EXISTING_TEAM_BUDGET_SQL, SEED_TEAM_SQL, team_budgets, team_metadata,
};
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater as _;
use betterlite_server_management::access_group_sync::team::TEAM_ADVISORY_LOCK_SQL;
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use rust_decimal::Decimal;
use std::time::Duration;
use tokio::time::timeout;

const CHECK_TIMEOUTS_SQL: &str = r#"
        CREATE FUNCTION check_budget_timeouts() RETURNS trigger AS $$
        BEGIN
            IF current_setting('statement_timeout')::interval <> interval '750ms'
                OR current_setting('lock_timeout')::interval <> interval '250ms' THEN
                RAISE EXCEPTION 'configured timeouts changed';
            END IF;
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER check_budget BEFORE INSERT ON "LiteLLM_BudgetTable"
            FOR EACH ROW EXECUTE FUNCTION check_budget_timeouts();
        CREATE TRIGGER check_membership BEFORE INSERT OR UPDATE ON "LiteLLM_TeamMembership"
            FOR EACH ROW EXECUTE FUNCTION check_budget_timeouts();
        CREATE TRIGGER check_metadata BEFORE UPDATE ON "LiteLLM_TeamTable"
            FOR EACH ROW EXECUTE FUNCTION check_budget_timeouts();
    "#;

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

#[tokio::test]
async fn team_writes_respect_shorter_operator_timeouts() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    case.execute(CHECK_TIMEOUTS_SQL).await;
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.database.store = case.separate_store(1);
    budgets
        .database
        .store
        .session()
        .await
        .unwrap()
        .batch_execute("SET statement_timeout = '750ms'; SET lock_timeout = '250ms'")
        .await
        .unwrap();
    budgets
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap();
    assert!(team_metadata(&case, TEAM_MEMBER_BUDGET_ID).await.is_some());
    budgets.database.store.pool.as_ref().unwrap().close();
    case.close().await;
}

#[tokio::test]
async fn advisory_lock_expiry_releases_the_team_writer() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let mut holder = case.store.session().await.unwrap();
    let lock = holder.transaction().await.unwrap();
    lock.query_one(TEAM_ADVISORY_LOCK_SQL, &[&"team-1"])
        .await
        .unwrap();
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.database.store = case.separate_store(1);
    budgets.deadline_seconds = 0.5_f64;
    let error = budgets
        .update_member_budget("team-1", Some(Decimal::new(25, 0)), &admin_token())
        .await
        .unwrap_err();
    assert!(
        error.message.contains("team budget access group sync")
            || error.message.contains("SQLSTATE"),
        "{}",
        error.message
    );
    assert!(team_metadata(&case, TEAM_MEMBER_BUDGET_ID).await.is_some());
    let writer = &budgets.database.store;
    timeout(Duration::from_secs(2), async {
        let session = writer.session().await.unwrap();
        session.query_one("SELECT 1", &[]).await.unwrap();
    })
    .await
    .expect("the writer can run a query while the advisory lock is still held");
    lock.rollback().await.unwrap();
    drop(holder);
    writer.pool.as_ref().unwrap().close();
    case.close().await;
}

#[tokio::test]
async fn relation_lock_expiry_releases_the_single_connection() {
    let case = Case::new().await;
    case.execute(SEED_TEAM_SQL).await;
    let mut holder = case.store.session().await.unwrap();
    let lock = holder.transaction().await.unwrap();
    lock.batch_execute(r#"LOCK TABLE "LiteLLM_ModelTable" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let caches = memory_caches();
    let mut budgets = team_budgets(&case, &caches);
    budgets.database.store = case.separate_store(1);
    budgets.deadline_seconds = 0.5_f64;
    let error = budgets
        .update_member_budget("team-1", Some(Decimal::ONE), &admin_token())
        .await
        .unwrap_err();
    assert!(
        error.message.contains("team budget find team") || error.message.contains("SQLSTATE"),
        "{}",
        error.message
    );
    let reader = &budgets.database.store;
    timeout(Duration::from_secs(2), async {
        let session = reader.session().await.unwrap();
        session.query_one("SELECT 1", &[]).await.unwrap();
    })
    .await
    .expect("the relation query must stop while the model table is still locked");
    lock.rollback().await.unwrap();
    drop(holder);
    reader.pool.as_ref().unwrap().close();
    case.close().await;
}
