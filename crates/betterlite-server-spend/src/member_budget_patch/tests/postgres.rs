use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Client, Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::timeout;
use tokio_postgres::NoTls;

use super::support::{TestClock, caller, json, member_target, patch, values};
use crate::budget_api::postgres::PostgresBudgetStore;
use crate::budget_api::service::BudgetContext;
use crate::member_budget_patch::entity::{
    EntityBudgetContext, EntityBudgetData, handle_budget_for_entity,
};
use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::ports::BudgetTable;
use crate::member_budget_patch::postgres::{PostgresBudgetTx, RepositoryBudgetTable};
use crate::member_budget_patch::upsert::{MembershipTarget, upsert_budget_and_membership};

const SEED_DEFAULT: &str = "INSERT INTO \"LiteLLM_BudgetTable\" (\"budget_id\", \"max_budget\", \"soft_budget\", \"model_max_budget\", \"budget_duration\", \"budget_reset_at\", \"allowed_models\", \"created_by\", \"updated_by\") VALUES ('team-default', 10.0, 2.0, '{\"gpt-4o\": 3}'::jsonb, '1d', '2030-06-01T00:00:00', ARRAY['gpt-4o'], 'seed', 'seed')";
const SEED_MEMBERSHIP: &str = "INSERT INTO \"LiteLLM_TeamMembership\" (\"user_id\", \"team_id\", \"budget_id\") VALUES ('member', 'team', 'team-default')";
const READ_LINKED: &str = "SELECT b.\"max_budget\", b.\"soft_budget\", b.\"budget_duration\", to_char(b.\"budget_reset_at\", 'YYYY-MM-DD\"T\"HH24:MI:SS'), b.\"allowed_models\", b.\"created_by\", b.\"updated_by\", jsonb_typeof(b.\"model_max_budget\")::text, m.\"budget_id\" FROM \"LiteLLM_TeamMembership\" AS m JOIN \"LiteLLM_BudgetTable\" AS b ON b.\"budget_id\" = m.\"budget_id\" WHERE m.\"user_id\" = 'member' AND m.\"team_id\" = 'team'";
const SEED_OLD_BUDGET: &str = "INSERT INTO \"LiteLLM_BudgetTable\" (\"budget_id\", \"max_budget\", \"created_by\", \"updated_by\") VALUES ('old-budget', 10.0, 'seed', 'seed')";
const SEED_GHOST_BUDGET: &str = "INSERT INTO \"LiteLLM_BudgetTable\" (\"budget_id\", \"max_budget\", \"created_by\", \"updated_by\") VALUES ('ghost-budget', 10.0, 'seed', 'seed')";
const SEED_OLD_MEMBERSHIP: &str = "INSERT INTO \"LiteLLM_TeamMembership\" (\"user_id\", \"team_id\", \"budget_id\") VALUES ('member', 'team', 'old-budget')";
const REPOINT_MEMBERSHIP: &str = "UPDATE \"LiteLLM_TeamMembership\" SET \"budget_id\" = 'old-budget' WHERE \"user_id\" = 'member' AND \"team_id\" = 'team'";
const LINKED_BUDGET: &str = "SELECT \"budget_id\" FROM \"LiteLLM_TeamMembership\" WHERE \"user_id\" = 'member' AND \"team_id\" = 'team'";
const FAIL_CONNECT: &str = "CREATE FUNCTION fail_member_connect() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'connect blocked'; END $$";
const FAIL_CONNECT_TRIGGER: &str = "CREATE TRIGGER fail_member_connect BEFORE INSERT OR UPDATE ON \"LiteLLM_TeamMembership\" FOR EACH ROW EXECUTE FUNCTION fail_member_connect()";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct Database {
    pub(crate) store: Arc<PostgresStore>,
    fixture: PostgresFixture,
}

impl Database {
    async fn provision(max_size: usize) -> Self {
        let url = Environment::parse_from(["member-budget-patch-postgres-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the database fixture");
        let target = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url");
        let pool = Pool::builder(Manager::new(target, NoTls))
            .max_size(max_size)
            .build()
            .expect("the database pool");
        Self {
            store: Arc::new(PostgresStore { pool: Some(pool) }),
            fixture,
        }
    }

    async fn execute(&self, sql: &str) {
        self.store
            .session()
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }

    async fn close(self) {
        let Self { store, fixture } = self;
        if let Some(pool) = store.pool.as_ref() {
            pool.close();
        }
        fixture.close_async().await.unwrap();
    }
}

async fn seed_default_rows(database: &Database) {
    database.execute(SEED_DEFAULT).await;
    database.execute(SEED_MEMBERSHIP).await;
}

async fn clone_member_budget(database: &Database) {
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(Some("team-default"), Some("team-default"), &shared);
    let data = patch(r#"{"max_budget":12.5}"#);
    let mut client = database.store.session().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    let tx = PostgresBudgetTx {
        session: &transaction,
    };
    upsert_budget_and_membership(&tx, &target, "member-user", &data, &reset_clock.clock())
        .await
        .unwrap();
    transaction.commit().await.unwrap();
}

async fn assert_cloned_row(database: &Database) {
    let client = database.store.session().await.unwrap();
    let row = client.query_one(READ_LINKED, &[]).await.unwrap();
    let max_budget: f64 = row.get(0);
    let soft_budget: f64 = row.get(1);
    let duration: String = row.get(2);
    let reset: String = row.get(3);
    let allowed: Vec<String> = row.get(4);
    let created_by: String = row.get(5);
    let updated_by: String = row.get(6);
    let model_type: String = row.get(7);
    let linked: String = row.get(8);
    assert!(max_budget.total_cmp(&12.5_f64).is_eq());
    assert!(soft_budget.total_cmp(&2.0_f64).is_eq());
    assert_eq!(duration, "1d");
    assert_eq!(reset, "2030-06-01T00:00:00");
    assert_eq!(allowed, vec![String::from("gpt-4o")]);
    assert_eq!(created_by, "member-user");
    assert_eq!(updated_by, "member-user");
    assert_eq!(model_type, "object");
    assert_ne!(linked, "team-default");
    let unchanged = client
        .query_one(
            "SELECT \"max_budget\" FROM \"LiteLLM_BudgetTable\" WHERE \"budget_id\" = 'team-default'",
            &[],
        )
        .await
        .unwrap();
    let default_max: f64 = unchanged.get(0);
    assert!(default_max.total_cmp(&10.0_f64).is_eq());
}

async fn create_entity_budget(table: &dyn BudgetTable, data: &EntityBudgetData) -> Option<String> {
    let api_caller = caller(Some("admin-user"));
    let budget_context = BudgetContext {
        store: None,
        caller: &api_caller,
    };
    let entity_clock = TestClock::new();
    let clock = entity_clock.clock();
    let context = EntityBudgetContext {
        table,
        budget: &budget_context,
        clock: &clock,
        budget_duration_cleared: false,
    };
    handle_budget_for_entity(data, None, &context)
        .await
        .unwrap()
}

async fn assert_entity_create_stores_jsonified_model(database: &Database) {
    let availability = Availability::default();
    let prisma = PrismaClient {
        writer: database.store.as_ref(),
        reader: database.store.as_ref(),
        availability: &availability,
    };
    let table = RepositoryBudgetTable { client: prisma };
    let data = EntityBudgetData::from_mapping(values(
        r#"{"max_budget":5.0,"model_max_budget":{"gpt-4o":2}}"#,
    ));
    let created = create_entity_budget(&table, &data).await.unwrap();
    let client = database.store.session().await.unwrap();
    let row = client
        .query_one(
            "SELECT \"max_budget\", jsonb_typeof(\"model_max_budget\")::text, \"model_max_budget\" #>> '{}' FROM \"LiteLLM_BudgetTable\" WHERE \"budget_id\" = $1",
            &[&created],
        )
        .await
        .unwrap();
    let max_budget: f64 = row.get(0);
    let stored_type: String = row.get(1);
    let stored_text: String = row.get(2);
    assert!(max_budget.total_cmp(&5.0_f64).is_eq());
    assert_eq!(stored_type, "string");
    assert_eq!(json(&stored_text), json(r#"{"gpt-4o":2}"#));
}

// The B725 repository table behind member creation, reading and updating an independently seeded row.
async fn assert_repository_find_and_update(database: &Database) {
    let availability = Availability::default();
    let prisma = PrismaClient {
        writer: database.store.as_ref(),
        reader: database.store.as_ref(),
        availability: &availability,
    };
    let table = RepositoryBudgetTable { client: prisma };
    let found = table.find_unique("team-default").await.unwrap().unwrap();
    assert_eq!(found.max_budget, Some(Decimal::from(10_i32)));
    assert!(table.find_unique("missing-budget").await.unwrap().is_none());
    table
        .update("team-default", values(r#"{"max_budget":8.0}"#))
        .await
        .unwrap();
    let updated = table.find_unique("team-default").await.unwrap().unwrap();
    assert_eq!(updated.max_budget, Some(Decimal::from(8_i32)));
}

// A disconnect with no membership row to clear fails the patch instead of silently succeeding.
async fn assert_disconnect_requires_membership(database: &Database) {
    database.execute(SEED_GHOST_BUDGET).await;
    let shared = BTreeSet::new();
    let target = MembershipTarget {
        team_id: "team",
        user_id: "ghost",
        existing_budget_id: Some("ghost-budget"),
        team_default_budget_id: None,
        shared_budget_ids: &shared,
    };
    let reset_clock = TestClock::new();
    let data = patch(r#"{"max_budget":null}"#);
    let mut client = database.store.session().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    let tx = PostgresBudgetTx {
        session: &transaction,
    };
    let outcome =
        upsert_budget_and_membership(&tx, &target, "member-user", &data, &reset_clock.clock())
            .await;
    assert!(matches!(outcome, Err(MemberBudgetError::MissingRow)));
    transaction.rollback().await.unwrap();
}

async fn run_patch(client: &mut Client, target: &MembershipTarget<'_>, body: &str) {
    let reset_clock = TestClock::new();
    let transaction = client.transaction().await.unwrap();
    let tx = PostgresBudgetTx {
        session: &transaction,
    };
    upsert_budget_and_membership(
        &tx,
        target,
        "member-user",
        &patch(body),
        &reset_clock.clock(),
    )
    .await
    .unwrap();
    transaction.commit().await.unwrap();
}

async fn linked_budget(client: &Client) -> Option<String> {
    client.query_one(LINKED_BUDGET, &[]).await.unwrap().get(0)
}

// A private member row is updated in place, then disconnected once its last limit is cleared.
async fn assert_private_update_and_disconnect(database: &Database) {
    database.execute(SEED_OLD_BUDGET).await;
    database.execute(REPOINT_MEMBERSHIP).await;
    let shared = BTreeSet::new();
    let target = member_target(Some("old-budget"), None, &shared);
    let mut client = database.store.session().await.unwrap();
    run_patch(&mut client, &target, r#"{"tpm_limit":null}"#).await;
    let row = client
        .query_one(
            "SELECT \"max_budget\", \"updated_by\" FROM \"LiteLLM_BudgetTable\" WHERE \"budget_id\" = 'old-budget'",
            &[],
        )
        .await
        .unwrap();
    let max_budget: f64 = row.get(0);
    let updated_by: String = row.get(1);
    assert!(max_budget.total_cmp(&10.0_f64).is_eq());
    assert_eq!(updated_by, "member-user");
    assert_eq!(linked_budget(&client).await.as_deref(), Some("old-budget"));
    run_patch(&mut client, &target, r#"{"max_budget":null}"#).await;
    assert_eq!(linked_budget(&client).await, None);
    let kept: i64 = client
        .query_one(
            "SELECT count(*) FROM \"LiteLLM_BudgetTable\" WHERE \"budget_id\" = 'old-budget'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(kept, 1);
}

pub(crate) async fn pinned_rows() {
    let database = Database::provision(2).await;
    seed_default_rows(&database).await;
    clone_member_budget(&database).await;
    assert_cloned_row(&database).await;
    assert_entity_create_stores_jsonified_model(&database).await;
    assert_repository_find_and_update(&database).await;
    assert_disconnect_requires_membership(&database).await;
    assert_private_update_and_disconnect(&database).await;
    database.close().await;
}

async fn rollback_after_connect_failure() {
    let database = Database::provision(2).await;
    database.execute(FAIL_CONNECT).await;
    database.execute(FAIL_CONNECT_TRIGGER).await;
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(None, None, &shared);
    let data = patch(r#"{"max_budget":5.0}"#);
    let mut client = database.store.session().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    let tx = PostgresBudgetTx {
        session: &transaction,
    };
    let outcome =
        upsert_budget_and_membership(&tx, &target, "member-user", &data, &reset_clock.clock())
            .await;
    assert!(outcome.is_err());
    transaction.rollback().await.unwrap();
    let budgets: i64 = client
        .query_one("SELECT count(*) FROM \"LiteLLM_BudgetTable\"", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(budgets, 0);
    let memberships: i64 = client
        .query_one("SELECT count(*) FROM \"LiteLLM_TeamMembership\"", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(memberships, 0);
    drop(client);
    database.close().await;
}

// The entity budget update path over B829's store, returning the id the entity should link to.
async fn update_entity_budget(
    database: &Database,
    data: &EntityBudgetData,
    existing_budget_id: &str,
) -> Option<String> {
    let availability = Availability::default();
    let prisma = PrismaClient {
        writer: database.store.as_ref(),
        reader: database.store.as_ref(),
        availability: &availability,
    };
    let table = RepositoryBudgetTable { client: prisma };
    let budget_store = PostgresBudgetStore {
        stores: RoutedStores::writer_only(Arc::clone(&database.store)),
    };
    let api_caller = caller(Some("admin-user"));
    let budget_context = BudgetContext {
        store: Some(&budget_store),
        caller: &api_caller,
    };
    let entity_clock = TestClock::new();
    let clock = entity_clock.clock();
    let context = EntityBudgetContext {
        table: &table,
        budget: &budget_context,
        clock: &clock,
        budget_duration_cleared: false,
    };
    handle_budget_for_entity(data, Some(existing_budget_id), &context)
        .await
        .unwrap()
}

async fn partial_update_survives_failed_relink() {
    let database = Database::provision(2).await;
    database.execute(SEED_OLD_BUDGET).await;
    database.execute(SEED_OLD_MEMBERSHIP).await;
    let data = EntityBudgetData::from_model(values(r#"{"max_budget":7.5}"#));
    let linked = update_entity_budget(&database, &data, "old-budget").await;
    assert_eq!(linked, Some(String::from("old-budget")));
    let relink = database
        .store
        .session()
        .await
        .unwrap()
        .execute(
            "UPDATE \"LiteLLM_TeamMembership\" SET \"budget_id\" = 'missing-budget' WHERE \"user_id\" = 'member' AND \"team_id\" = 'team'",
            &[],
        )
        .await;
    relink.unwrap_err();
    let row = database
        .store
        .session()
        .await
        .unwrap()
        .query_one(
            "SELECT \"max_budget\" FROM \"LiteLLM_BudgetTable\" WHERE \"budget_id\" = 'old-budget'",
            &[],
        )
        .await
        .unwrap();
    let max_budget: f64 = row.get(0);
    assert!(max_budget.total_cmp(&7.5_f64).is_eq());
    database.close().await;
}

pub(crate) async fn failure_effects() {
    rollback_after_connect_failure().await;
    partial_update_survives_failed_relink().await;
}

async fn assert_linked_budget(client: &Client, expected: f64) {
    let linked: String = client
        .query_one(
            "SELECT \"budget_id\" FROM \"LiteLLM_TeamMembership\" WHERE \"user_id\" = 'member' AND \"team_id\" = 'team'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_ne!(linked, "");
    let row = client
        .query_one(
            "SELECT \"max_budget\" FROM \"LiteLLM_BudgetTable\" WHERE \"budget_id\" = $1",
            &[&linked],
        )
        .await
        .unwrap();
    let max_budget: f64 = row.get(0);
    assert!(max_budget.total_cmp(&expected).is_eq());
}

#[tokio::test]
async fn transaction_reused() {
    let database = Database::provision(1).await;
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(None, None, &shared);
    let data = patch(r#"{"max_budget":11.0}"#);
    let mut client = database.store.session().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    let tx = PostgresBudgetTx {
        session: &transaction,
    };
    let outcome = timeout(
        Duration::from_secs(5),
        upsert_budget_and_membership(&tx, &target, "member-user", &data, &reset_clock.clock()),
    )
    .await;
    assert!(
        outcome.is_ok(),
        "the upsert waited for a second pooled connection"
    );
    outcome.unwrap().unwrap();
    transaction.commit().await.unwrap();
    assert_linked_budget(&client, 11.0).await;
    drop(client);
    database.close().await;
}

#[tokio::test]
async fn create_then_upsert_failure_rolls_back() {
    let database = Database::provision(2).await;
    database.execute(FAIL_CONNECT).await;
    database.execute(FAIL_CONNECT_TRIGGER).await;
    let reset_clock = TestClock::new();
    let shared = BTreeSet::new();
    let target = member_target(None, None, &shared);
    let data = patch(r#"{"max_budget":5.0}"#);
    let mut client = database.store.session().await.unwrap();
    let transaction = client.transaction().await.unwrap();
    let tx = PostgresBudgetTx {
        session: &transaction,
    };
    let outcome =
        upsert_budget_and_membership(&tx, &target, "member-user", &data, &reset_clock.clock())
            .await;
    assert!(outcome.is_err());
    transaction.rollback().await.unwrap();
    let budgets: i64 = client
        .query_one("SELECT count(*) FROM \"LiteLLM_BudgetTable\"", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(budgets, 0);
    drop(client);
    database.close().await;
}
