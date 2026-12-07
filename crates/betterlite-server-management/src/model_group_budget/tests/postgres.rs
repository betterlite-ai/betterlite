use std::sync::Arc;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::model_group_budget::budget::BudgetClock;
use crate::model_group_budget::handlers::{BudgetActor, BudgetWriteDeps, clear_budget, set_budget};
use crate::model_group_budget::postgres::PostgresSharedBudgets;
use crate::model_group_budget::request::AccessGroupBudgetRequest;
use crate::model_group_budget::testing::cache::{RecordingCache, lock};
use crate::model_group_data::ports::{BudgetInclude, GroupDatabase as _};
use crate::model_group_data::store::PostgresGroupData;
use crate::model_group_data::types::GroupBudgetRow;

use super::support::{GROUP, now};

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn postgres_pool() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["model-group-budget-postgres-tests"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("the database fixture");
    let pool = Pool::builder(Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url"),
        NoTls,
    ))
    .max_size(1)
    .build()
    .expect("the database pool");
    (fixture, pool)
}

async fn execute(pool: &Pool, sql: &str) {
    let client = pool.get().await.expect("the database connection");
    client.batch_execute(sql).await.expect("the seeded rows");
}

async fn count(pool: &Pool, table: &str) -> i64 {
    let client = pool.get().await.expect("the database connection");
    let sql = format!(r#"SELECT count(*) FROM "{table}""#);
    client
        .query_one(&sql, &[])
        .await
        .expect("the row count")
        .get(0)
}

struct PostgresFixtureStore {
    store: Arc<PostgresStore>,
    availability: Availability,
}

impl PostgresFixtureStore {
    fn new(pool: &Pool) -> Self {
        Self {
            store: Arc::new(PostgresStore {
                pool: Some(pool.clone()),
            }),
            availability: Availability::default(),
        }
    }

    fn database(&self) -> PostgresGroupData<'_> {
        PostgresGroupData {
            client: Some(PrismaClient {
                writer: self.store.as_ref(),
                reader: self.store.as_ref(),
                availability: &self.availability,
            }),
        }
    }

    fn writes(&self) -> PostgresSharedBudgets {
        PostgresSharedBudgets::new(Arc::clone(&self.store))
    }
}

struct BudgetRig {
    settings: BudgetResetSettings,
    timezones: TimeZoneDatabase,
    cache: RecordingCache,
    writes: PostgresSharedBudgets,
}

impl BudgetRig {
    fn new(store: &PostgresFixtureStore) -> Self {
        Self {
            settings: BudgetResetSettings::default(),
            timezones: TimeZoneDatabase::from_env(),
            cache: RecordingCache::default(),
            writes: store.writes(),
        }
    }

    fn deps(&self) -> BudgetWriteDeps<'_, PostgresSharedBudgets, RecordingCache> {
        BudgetWriteDeps {
            writes: &self.writes,
            cache: &self.cache,
            clock: BudgetClock {
                now: now(),
                reset: &self.settings,
                database: &self.timezones,
            },
        }
    }
}

async fn joined_row(store: &PostgresFixtureStore) -> GroupBudgetRow {
    store
        .database()
        .budget_find_unique(
            GROUP,
            BudgetInclude {
                litellm_budget_table: true,
            },
        )
        .await
        .expect("the joined row read")
        .expect("the link row")
}

fn actor() -> BudgetActor<'static> {
    BudgetActor {
        user_id: Some("user-1"),
        admin_name: LITELLM_PROXY_ADMIN_NAME,
    }
}

fn max_budget_request(max_budget: i64) -> AccessGroupBudgetRequest {
    AccessGroupBudgetRequest {
        budget_id: None,
        max_budget: Some(Decimal::from(max_budget)),
        soft_budget: None,
        budget_duration: None,
    }
}

const GROUP_DEPLOYMENT: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'gpt-4o', '{}', '{"access_groups": ["production-models"]}', 'seed', 'seed');
"#;

const SEEDED_BUDGET: &str = r#"
INSERT INTO "LiteLLM_BudgetTable"
    ("budget_id", "max_budget", "soft_budget", "budget_duration", "budget_reset_at", "created_by", "updated_by")
    VALUES ('budget-1', 25.0, NULL, NULL, NULL, 'seed', 'seed');
"#;

const SEEDED_LINK: &str = r#"
INSERT INTO "LiteLLM_ModelAccessGroupBudgetTable"
    ("access_group_name", "spend", "budget_id", "created_by", "updated_by")
    VALUES ('production-models', 3.5, 'budget-1', 'seed', 'seed');
"#;

async fn link_actors(pool: &Pool) -> (String, String) {
    let client = pool.get().await.expect("the database connection");
    let row = client
        .query_one(
            r#"SELECT "created_by", "updated_by" FROM "LiteLLM_ModelAccessGroupBudgetTable"
               WHERE "access_group_name" = $1"#,
            &[&GROUP],
        )
        .await
        .expect("the link row");
    (row.get(0), row.get(1))
}

#[tokio::test]
async fn postgres_create_commits_the_budget_before_linking_it() {
    let (fixture, pool) = postgres_pool().await;
    execute(&pool, GROUP_DEPLOYMENT).await;
    let store = PostgresFixtureStore::new(&pool);
    let rig = BudgetRig::new(&store);
    let response = set_budget(
        &store.database(),
        rig.deps(),
        GROUP,
        &max_budget_request(42),
        &actor(),
    )
    .await
    .expect("the group exists");
    let budget = response.budget.expect("the created budget");
    assert_eq!(budget.max_budget, Some(Decimal::from(42_i32)));
    let joined = joined_row(&store).await;
    assert_eq!(joined.spend, Some(Decimal::ZERO));
    assert_eq!(joined.budget_id.as_deref(), Some(budget.budget_id.as_str()));
    let linked = joined.litellm_budget_table.expect("the joined budget");
    assert_eq!(linked.max_budget, Some(Decimal::from(42_i32)));
    let (created_by, updated_by) = link_actors(&pool).await;
    assert_eq!(created_by, "user-1");
    assert_eq!(updated_by, "user-1");
    assert_eq!(lock(&rig.cache.evictions).len(), 1);
    pool.close();
    fixture.close_async().await.expect("the fixture teardown");
}

#[tokio::test]
async fn postgres_update_keeps_the_link_spend_and_creator() {
    let (fixture, pool) = postgres_pool().await;
    execute(&pool, GROUP_DEPLOYMENT).await;
    execute(&pool, SEEDED_BUDGET).await;
    execute(&pool, SEEDED_LINK).await;
    let store = PostgresFixtureStore::new(&pool);
    let rig = BudgetRig::new(&store);
    let response = set_budget(
        &store.database(),
        rig.deps(),
        GROUP,
        &max_budget_request(50),
        &actor(),
    )
    .await
    .expect("the group exists");
    let budget = response.budget.expect("the updated budget");
    assert_eq!(budget.budget_id, "budget-1");
    assert_eq!(budget.max_budget, Some(Decimal::from(50_i32)));
    assert_eq!(response.spend, Decimal::new(35, 1));
    let joined = joined_row(&store).await;
    assert_eq!(joined.spend, Some(Decimal::new(35, 1)));
    assert_eq!(
        joined
            .litellm_budget_table
            .expect("the joined budget")
            .max_budget,
        Some(Decimal::from(50_i32))
    );
    let (created_by, updated_by) = link_actors(&pool).await;
    assert_eq!(created_by, "seed");
    assert_eq!(updated_by, "user-1");
    pool.close();
    fixture.close_async().await.expect("the fixture teardown");
}

#[tokio::test]
async fn postgres_delete_keeps_the_shared_budget_row() {
    let (fixture, pool) = postgres_pool().await;
    execute(&pool, GROUP_DEPLOYMENT).await;
    execute(&pool, SEEDED_BUDGET).await;
    execute(&pool, SEEDED_LINK).await;
    let store = PostgresFixtureStore::new(&pool);
    let cache = RecordingCache::default();
    let response = clear_budget(&store.database(), &cache, GROUP)
        .await
        .expect("the group exists");
    assert!(response.budget_deleted);
    assert_eq!(
        response.message,
        "Budget for access group 'production-models' deleted successfully"
    );
    assert_eq!(count(&pool, "LiteLLM_ModelAccessGroupBudgetTable").await, 0);
    assert_eq!(count(&pool, "LiteLLM_BudgetTable").await, 1);
    assert_eq!(count(&pool, "LiteLLM_ProxyModelTable").await, 1);
    assert_eq!(lock(&cache.evictions).len(), 1);
    pool.close();
    fixture.close_async().await.expect("the fixture teardown");
}
