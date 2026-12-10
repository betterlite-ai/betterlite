use super::super::budgets::MemberBudgets;
use super::super::testing::database::{database, stored_budgets};
use super::super::{references::References as _, testing::Fixture};
use super::support::{send, state};
use betterlite_config::sections::{budget_reset::BudgetResetSettings, team_fields::Settings};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use std::collections::BTreeMap;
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
        ..Fixture::default()
    });
    let mut routes = state(&fake, true);
    routes.references = Some(Arc::new(store));
    routes.budgets = Arc::new(MemberBudgets {
        effects: Arc::<Fixture>::clone(&fake),
        general: GeneralSettingsMap {
            entries: BTreeMap::new(),
        },
        fields: Settings::default(),
        reset: BudgetResetSettings::default(),
        timezone: TimeZoneDatabase::from_env(),
        now: Utc::now,
    });
    let input = r#"{"teams":[{"team_id":"a","max_budget_in_team":1},{"team_id":"b","max_budget_in_team":2},{"team_id":"c","max_budget_in_team":3}]}"#;
    assert_eq!(
        send(&fake, routes, "/update/internal_user_settings", Some(input))
            .await
            .0,
        500
    );
    let budgets = stored_budgets(&pool).await;
    assert_eq!(budgets, [Some("1".to_owned()), None, Some("3".to_owned())]);
    assert!(fake.runtime.lock().unwrap().as_ref().unwrap()["teams"].is_array());
    assert!(fake.audits.lock().unwrap().is_empty());
    assert!(fake.saved.lock().unwrap().is_none());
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
        ["a".to_owned()].into_iter().collect()
    );
    pool.close();
    fixture.close_async().await.unwrap();
}
