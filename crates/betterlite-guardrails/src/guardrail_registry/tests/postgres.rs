use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_redis::config_sync::publish::{PublishChange, PublishFuture};
use clap::Parser;
use deadpool_postgres::{GenericClient as _, Manager, Pool};
use secrecy::SecretString;
use tokio::task::yield_now;
use tokio_postgres::NoTls;

use crate::guardrail_registry::postgres_rows::DatabaseGuardrailRows;

use super::{
    BEDROCK_PARAMS, ExposeSecret as _, GuardrailRegistry, GuardrailRows as _, GuardrailUpdate,
    NewGuardrailRow, RegistryError, RowsError, Timestamp, handler, now, row,
};
use crate::guardrail_startup::poll::poll_database;
use crate::guardrail_startup::runtime::GuardrailRuntime;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Case {
    fixture: PostgresFixture,
    store: PostgresStore,
}

impl Case {
    async fn start() -> Self {
        let url = Environment::parse_from(["guardrail-rows-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .build()
            .unwrap();
        Self {
            fixture,
            store: PostgresStore { pool: Some(pool) },
        }
    }

    async fn seed(&self, sql: &str) {
        let client = self.store.session().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    async fn close(self) {
        self.store.pool.unwrap().close();
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

fn new_row() -> NewGuardrailRow {
    NewGuardrailRow {
        guardrail_id: "g-1".to_owned(),
        created_at: now(),
        fields: update_row(),
    }
}

fn update_row() -> GuardrailUpdate {
    GuardrailUpdate {
        guardrail_name: "pii-guard".to_owned(),
        litellm_params: "{}".to_owned(),
        guardrail_info: "{}".to_owned(),
        updated_at: now(),
    }
}

fn recording_publisher(journal: &Arc<Mutex<Vec<String>>>) -> PublishChange<TableError> {
    let entries = Arc::clone(journal);
    Arc::new(move |object_type: &str| -> PublishFuture<TableError> {
        entries.lock().unwrap().push(object_type.to_owned());
        Box::pin(async { Ok(()) })
    })
}

fn adapter() -> DatabaseGuardrailRows {
    let publish: PublishChange<TableError> = redis_config_change_publisher(None);
    DatabaseGuardrailRows::new(
        Arc::new(OnceLock::new()),
        Arc::new(OnceLock::new()),
        Arc::new(Availability::default()),
        publish,
    )
}

fn runtime_over_unfilled_slot() -> GuardrailRuntime<DatabaseGuardrailRows> {
    let publish: PublishChange<TableError> = redis_config_change_publisher(None);
    let rows = DatabaseGuardrailRows::new(
        Arc::new(OnceLock::new()),
        Arc::new(OnceLock::new()),
        Arc::new(Availability::default()),
        publish,
    );
    GuardrailRuntime::new(handler(), GuardrailRegistry::new(rows))
}

fn connected_rows(case: &Case, journal: &Arc<Mutex<Vec<String>>>) -> DatabaseGuardrailRows {
    let slot = Arc::new(OnceLock::new());
    assert!(slot.set(Arc::new(case.store.clone())).err().is_none());
    DatabaseGuardrailRows::new(
        Arc::clone(&slot),
        slot,
        Arc::new(Availability::default()),
        recording_publisher(journal),
    )
}

#[tokio::test]
async fn rows_postgres_adapter_reports_the_missing_connection() {
    let rows = adapter();
    assert!(matches!(
        rows.create(new_row()).await,
        Err(RowsError::Database(DbError::NoDbConnected))
    ));
    assert!(matches!(
        rows.delete("g-1").await,
        Err(RowsError::Database(DbError::NoDbConnected))
    ));
    assert!(matches!(
        rows.update("g-1", update_row()).await,
        Err(RowsError::Database(DbError::NoDbConnected))
    ));
    assert!(matches!(
        rows.find_active().await,
        Err(RowsError::Database(DbError::NoDbConnected))
    ));
    assert!(matches!(
        rows.find_by_id("g-1").await,
        Err(RowsError::Database(DbError::NoDbConnected))
    ));
    assert!(matches!(
        rows.find_by_name("pii-guard").await,
        Err(RowsError::Database(DbError::NoDbConnected))
    ));
}

#[tokio::test]
async fn owned_runtime_outlives_the_scope_that_built_it() {
    let runtime = runtime_over_unfilled_slot();
    poll_database(&runtime).await;
    let error = runtime
        .registry()
        .get_all_guardrails_from_db()
        .await
        .expect_err("the unfilled slot has no database");
    assert!(matches!(
        error,
        RegistryError::Database { source, .. }
            if matches!(
                source.as_ref(),
                RegistryError::Rows(RowsError::Database(DbError::NoDbConnected))
            )
    ));
    assert!(
        runtime
            .handler()
            .read()
            .await
            .list_in_memory_guardrails()
            .is_empty()
    );
}

#[tokio::test]
async fn owned_rows_read_active_rows_once_the_slot_is_filled() {
    let case = Case::start().await;
    case.seed(
        r#"INSERT INTO "LiteLLM_GuardrailsTable"
            (guardrail_id, guardrail_name, litellm_params, guardrail_info, created_at, updated_at)
        VALUES ('g-1', 'pii-guard',
            to_jsonb('{"guardrail":"bedrock","mode":"pre_call"}'::text),
            to_jsonb('{}'::text),
            '2026-01-02 03:04:05', '2026-01-02 03:04:05')"#,
    )
    .await;
    let slot = Arc::new(OnceLock::new());
    let availability = Arc::new(Availability::default());
    let publish: PublishChange<TableError> = redis_config_change_publisher(None);
    let rows = DatabaseGuardrailRows::new(
        Arc::clone(&slot),
        Arc::new(OnceLock::new()),
        Arc::clone(&availability),
        publish,
    );
    let error = rows
        .find_active()
        .await
        .expect_err("the slot is still empty");
    assert!(matches!(error, RowsError::Database(DbError::NoDbConnected)));
    assert!(slot.set(Arc::new(case.store.clone())).err().is_none());
    let mut expected = row("g-1", "pii-guard");
    expected.litellm_params = Some(serde_json::to_string(BEDROCK_PARAMS).unwrap());
    expected.guardrail_info = Some(serde_json::to_string("{}").unwrap());
    assert_eq!(rows.find_active().await.unwrap(), vec![expected]);
    case.close().await;
}

#[tokio::test]
async fn owned_rows_create_and_read_after_the_slot_is_filled() {
    let case = Case::start().await;
    let journal = Arc::new(Mutex::new(Vec::new()));
    let rows = connected_rows(&case, &journal);
    let created = rows.create(new_row()).await.unwrap();
    let empty_json = serde_json::to_string("{}").unwrap();
    assert_eq!(created.guardrail_id, "g-1");
    assert_eq!(created.guardrail_name, "pii-guard");
    assert_eq!(created.litellm_params.as_deref(), Some(empty_json.as_str()));
    assert_eq!(created.guardrail_info.as_deref(), Some(empty_json.as_str()));
    assert_eq!(created.status, "active");
    assert_eq!(created.created_at, Timestamp::Naive(now().naive_utc()));
    assert_eq!(created.updated_at, Timestamp::Naive(now().naive_utc()));
    assert_eq!(
        journal.lock().unwrap().as_slice(),
        ["litellm_guardrailstable"]
    );
    assert_eq!(rows.find_by_id("g-1").await.unwrap(), Some(created.clone()));
    assert_eq!(
        rows.find_by_name("pii-guard").await.unwrap(),
        Some(created.clone())
    );
    assert_eq!(rows.find_active().await.unwrap(), vec![created]);
    assert_eq!(journal.lock().unwrap().len(), 1);
    case.close().await;
}

#[tokio::test]
async fn owned_rows_update_and_delete_after_the_slot_is_filled() {
    let case = Case::start().await;
    let journal = Arc::new(Mutex::new(Vec::new()));
    let rows = connected_rows(&case, &journal);
    rows.create(new_row()).await.unwrap();
    let update = GuardrailUpdate {
        guardrail_name: "updated-guard".to_owned(),
        litellm_params: BEDROCK_PARAMS.to_owned(),
        guardrail_info: "{}".to_owned(),
        updated_at: now(),
    };
    let updated = rows.update("g-1", update).await.unwrap().unwrap();
    let encoded_params = serde_json::to_string(BEDROCK_PARAMS).unwrap();
    assert_eq!(updated.guardrail_name, "updated-guard");
    assert_eq!(
        updated.litellm_params.as_deref(),
        Some(encoded_params.as_str())
    );
    assert!(
        rows.update("missing", update_row())
            .await
            .unwrap()
            .is_none()
    );
    rows.delete("g-1").await.unwrap();
    assert!(matches!(
        rows.delete("g-1").await,
        Err(RowsError::MissingRow)
    ));
    assert!(rows.find_active().await.unwrap().is_empty());
    case.close().await;
}

// the same id under a different name on each side, so a read names the database that answered it
fn named_row_seed(name: &str) -> String {
    format!(
        "INSERT INTO \"LiteLLM_GuardrailsTable\" \
            (guardrail_id, guardrail_name, litellm_params, guardrail_info, created_at, updated_at) \
        VALUES ('g-1', '{name}', to_jsonb('{{}}'::text), to_jsonb('{{}}'::text), \
            '2026-01-02 03:04:05', '2026-01-02 03:04:05')"
    )
}

#[tokio::test]
async fn guardrail_rows_read_the_replica() {
    let writer = Case::start().await;
    let reader = Case::start().await;
    writer.seed(&named_row_seed("writer-guard")).await;
    reader.seed(&named_row_seed("reader-guard")).await;
    let store_slot = Arc::new(OnceLock::new());
    let reader_slot = Arc::new(OnceLock::new());
    assert!(
        store_slot
            .set(Arc::new(writer.store.clone()))
            .err()
            .is_none()
    );
    let availability = Arc::new(Availability::default());
    let journal = Arc::new(Mutex::new(Vec::new()));
    let rows = DatabaseGuardrailRows::new(
        Arc::clone(&store_slot),
        Arc::clone(&reader_slot),
        Arc::clone(&availability),
        recording_publisher(&journal),
    );
    let before = rows.find_by_id("g-1").await.unwrap().unwrap();
    assert_eq!(before.guardrail_name, "writer-guard");
    assert!(
        reader_slot
            .set(Arc::new(reader.store.clone()))
            .err()
            .is_none()
    );
    let routed = rows.find_by_id("g-1").await.unwrap().unwrap();
    assert_eq!(routed.guardrail_name, "reader-guard");
    let mut created = new_row();
    created.guardrail_id = "g-2".to_owned();
    rows.create(created).await.unwrap();
    let client = writer.store.session().await.unwrap();
    let written = client
        .query_one(
            "SELECT count(*) FROM \"LiteLLM_GuardrailsTable\" WHERE guardrail_id = 'g-2'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(written.get::<_, i64>(0), 1);
    drop(client);
    availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let degraded = rows.find_by_id("g-1").await.unwrap().unwrap();
    assert_eq!(degraded.guardrail_name, "writer-guard");
    writer.close().await;
    reader.close().await;
}
