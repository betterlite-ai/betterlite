#![cfg(test)]

use std::sync::Arc;

use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::NaiveDate;
use clap::Parser;
use deadpool_postgres::Manager;
use deadpool_postgres::Pool;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use tokio_postgres::NoTls;

use crate::list_api::plan::build::build_query_plan;
use crate::list_api::plan::query::decode_list_query;
use crate::list_api::plan::types::QueryPlan;
use crate::list_api::plan::types::Scope;

use super::super::spec::budgets_list_spec;
use super::super::store::BudgetListError;
use super::super::store::BudgetListStore as _;
use super::super::store::PostgresBudgetListStore;

const TABLES: &str = r#"
CREATE TABLE "LiteLLM_BudgetTable" (
    "budget_id" TEXT NOT NULL PRIMARY KEY,
    "max_budget" DOUBLE PRECISION,
    "soft_budget" DOUBLE PRECISION,
    "tpm_limit" BIGINT,
    "rpm_limit" BIGINT,
    "tpd_limit" BIGINT,
    "budget_duration" TEXT,
    "budget_reset_at" TIMESTAMP(3),
    "created_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "updated_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP
);
"#;

const SEED: &str = r#"
INSERT INTO "LiteLLM_BudgetTable"
    (budget_id, max_budget, soft_budget, tpm_limit, rpm_limit, tpd_limit, budget_duration, budget_reset_at, created_at, updated_at)
VALUES
    ('team-a', 12.5, 2.75, NULL, NULL, NULL, '30d', '2026-02-01 00:00:00', '2026-01-03 10:00:00', '2026-01-03 10:00:00'),
    ('team-b', NULL, NULL, 60000, 6000, 90000, '7d', NULL, '2026-01-03 10:00:00', '2026-01-03 10:00:00'),
    ('alpha', 3.0, NULL, NULL, NULL, NULL, NULL, NULL, '2026-01-01 09:30:00.125', '2026-01-01 09:30:00.125');
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Arc<PostgresStore>) {
    let url = Environment::parse_from(["budget-list-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![TABLES.to_owned()])
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    let store = Arc::new(PostgresStore { pool: Some(pool) });
    (fixture, store)
}

async fn seed(store: &PostgresStore) {
    let client = store.session().await.unwrap();
    client.batch_execute(SEED).await.unwrap();
}

fn plan(query: &str) -> QueryPlan {
    let decoded = decode_list_query(query.as_bytes());
    build_query_plan(&budgets_list_spec(), &decoded.last_value, &Scope::All).expect("a valid plan")
}

fn budget_store(store: &Arc<PostgresStore>) -> PostgresBudgetListStore {
    PostgresBudgetListStore {
        store: Arc::clone(store),
    }
}

fn at(day: u32, hour: u32, minute: u32, micros: u32) -> chrono::NaiveDateTime {
    NaiveDate::from_ymd_opt(2026, 1, day)
        .and_then(|date| date.and_hms_micro_opt(hour, minute, 0, micros))
        .expect("a representable timestamp")
}

#[tokio::test]
async fn page_selection_orders_by_created_at_desc_then_budget_id() {
    let (fixture, store) = database().await;
    seed(&store).await;
    let budgets = budget_store(&store);
    let first = plan("page_size=2");
    assert_eq!(budgets.count(&first.where_).await.unwrap(), 3);
    let first_rows = budgets.find_many(&first).await.unwrap();
    let first_ids: Vec<&str> = first_rows
        .iter()
        .map(|row| row.budget_id.as_str())
        .collect();
    assert_eq!(first_ids, vec!["team-a", "team-b"]);
    assert_eq!(first_rows[0].max_budget, Some("12.5".parse().unwrap()));
    assert_eq!(first_rows[0].soft_budget, Some("2.75".parse().unwrap()));
    assert_eq!(first_rows[0].budget_duration.as_deref(), Some("30d"));
    assert_eq!(first_rows[1].max_budget, None);
    assert_eq!(first_rows[1].tpm_limit, Some(60_000));
    assert_eq!(first_rows[1].rpm_limit, Some(6_000));
    assert_eq!(first_rows[1].tpd_limit, Some(90_000));
    assert_eq!(first_rows[1].budget_reset_at, None);
    assert_eq!(first_rows[1].created_at, at(3, 10, 0, 0));

    let second = plan("page=2&page_size=2");
    let second_rows = budgets.find_many(&second).await.unwrap();
    let second_ids: Vec<&str> = second_rows
        .iter()
        .map(|row| row.budget_id.as_str())
        .collect();
    assert_eq!(second_ids, vec!["alpha"]);
    assert_eq!(second_rows[0].created_at, at(1, 9, 30, 125_000));

    let null_last = plan("sort=-max_budget");
    let null_rows = budgets.find_many(&null_last).await.unwrap();
    let null_ids: Vec<&str> = null_rows.iter().map(|row| row.budget_id.as_str()).collect();
    assert_eq!(null_ids, vec!["team-a", "alpha", "team-b"]);

    let past_end = plan("page=5&page_size=2");
    assert!(budgets.find_many(&past_end).await.unwrap().is_empty());
    store.pool.as_ref().expect("a pool").close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn filters_and_search_bind_the_same_predicates_for_count_and_page() {
    let (fixture, store) = database().await;
    seed(&store).await;
    let budgets = budget_store(&store);
    let filtered = plan(
        "q=team&filter%5Bbudget_duration%5D%5Bin%5D=7d,30d&filter%5Bmax_budget%5D%5Bgte%5D=10",
    );
    assert_eq!(budgets.count(&filtered.where_).await.unwrap(), 1);
    let filtered_rows = budgets.find_many(&filtered).await.unwrap();
    let filtered_ids: Vec<&str> = filtered_rows
        .iter()
        .map(|row| row.budget_id.as_str())
        .collect();
    assert_eq!(filtered_ids, vec!["team-a"]);

    let null_budgets = plan("filter%5Bmax_budget%5D%5Bis_null%5D=true");
    assert_eq!(budgets.count(&null_budgets.where_).await.unwrap(), 1);
    let null_ids: Vec<String> = budgets
        .find_many(&null_budgets)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.budget_id)
        .collect();
    assert_eq!(null_ids, vec!["team-b"]);

    let searched = plan("q=alp");
    assert_eq!(budgets.count(&searched.where_).await.unwrap(), 1);
    store.pool.as_ref().expect("a pool").close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_failed_query_maps_to_a_store_error() {
    let (fixture, store) = database().await;
    let budgets = budget_store(&store);
    let client = store.session().await.unwrap();
    client
        .batch_execute(r#"DROP TABLE "LiteLLM_BudgetTable""#)
        .await
        .unwrap();
    let failing = plan("");
    assert!(matches!(
        budgets.count(&failing.where_).await,
        Err(BudgetListError::Query(_))
    ));
    assert!(matches!(
        budgets.find_many(&failing).await,
        Err(BudgetListError::Query(_))
    ));
    store.pool.as_ref().expect("a pool").close();
    fixture.close_async().await.unwrap();
}
