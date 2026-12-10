use super::super::testing::database::{attach_budgets, database, stored_budgets};
use super::super::testing::support::{send, state};
use super::super::{
    references::References as _,
    testing::{Fixture, Observations},
};
use betterlite_db::postgres_store::session::PostgresStore;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[tokio::test]
async fn failed_middle_update_and_save_retain_database_writes() {
    let (fixture, pool) = database().await;
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    let fake = Arc::new(Fixture {
        postgres: Some(store.clone()),
        fail_save: true,
        failed_team: Some("b".to_owned()),
        config: BTreeMap::new(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failure: None,
        observed: Observations::default(),
    });
    let mut routes = state(&fake, true);
    attach_budgets(&mut routes, store, &fake);
    let input = r#"{"teams":[{"team_id":"a","max_budget_in_team":1},{"team_id":"b","max_budget_in_team":2},{"team_id":"c","max_budget_in_team":3}]}"#;
    assert_eq!(
        send(&fake, routes, "/update/internal_user_settings", Some(input))
            .await
            .0,
        500
    );
    let budgets = stored_budgets(&pool).await;
    let expected = [Some(Decimal::ONE), None, Some(Decimal::from(3_u32))];
    assert_eq!(budgets, expected);
    assert!(fake.observed.runtime.lock().unwrap().as_ref().unwrap()["teams"].is_array());
    assert!(fake.observed.audits.lock().unwrap().is_empty());
    assert!(fake.observed.saved.lock().unwrap().is_none());
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn postgres_reference_membership() {
    let (fixture, pool) = database().await;
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    assert!(store.organization_exists("org").await.unwrap());
    assert!(!store.organization_exists("").await.unwrap());
    assert_eq!(
        store
            .team_ids(&["a".to_owned(), "absent".to_owned()])
            .await
            .unwrap(),
        BTreeSet::from(["a".to_owned()])
    );
    pool.close();
    fixture.close_async().await.unwrap();
}
