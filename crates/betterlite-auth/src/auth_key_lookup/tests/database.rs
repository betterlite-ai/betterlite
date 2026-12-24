#![cfg(test)]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use betterlite_db::combined_key_read::error::{DatabaseFailure, KeyReadError};
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_faults::ErrorType;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::SecretString;
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use super::support::{FakeSource, reader};
use crate::auth_key_lookup::error::KeyLookupError;
use crate::auth_key_lookup::jwt::{
    DatabaseJwtMappings, JwtError, JwtMappingSource as _, get_jwt_key_mapping_object,
};
use crate::auth_read::jwt_rows::JwtMappingRow;

const SCHEMA: &str = r#"CREATE TABLE "LiteLLM_JWTKeyMapping" (
    id text, token text, jwt_issuer text, jwt_claim_name text, jwt_claim_value text, is_active boolean);
INSERT INTO "LiteLLM_JWTKeyMapping" VALUES
    ('a', 'scoped', 'issuer', 'group', 'dev', true),
    ('b', 'global', '', 'group', 'dev', true),
    ('c', 'inactive', 'other', 'group', 'dev', false);"#;

// the replica holds only the scoped mapping, under its own token, so a read names the side that answered
const REPLICA_SCHEMA: &str = r#"CREATE TABLE "LiteLLM_JWTKeyMapping" (
    id text, token text, jwt_issuer text, jwt_claim_name text, jwt_claim_value text, is_active boolean);
INSERT INTO "LiteLLM_JWTKeyMapping" VALUES ('a', 'replica', 'issuer', 'group', 'dev', true);"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
    database_with(SCHEMA).await
}

async fn database_with(schema: &str) -> (PostgresFixture, Pool) {
    let configured = Environment::parse_from(["key-lookup-tests"])
        .url
        .map(SecretString::from);
    let fixture =
        PostgresFixture::provision_with_statements(configured.as_ref(), vec![schema.to_owned()])
            .resolve()
            .await
            .unwrap();
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .max_size(2)
        .build()
        .unwrap();
    (fixture, pool)
}

fn mapping_source(pool: Option<Pool>) -> DatabaseJwtMappings {
    DatabaseJwtMappings {
        stores: RoutedStores::writer_only(Arc::new(PostgresStore { pool })),
        default_deadline_seconds: f64::INFINITY,
        tracker: Arc::new(DbLookupStallTracker {
            clock: SystemClock,
            last_hit: Mutex::new(None),
        }),
        tasks: TaskTracker::new(),
    }
}

#[tokio::test]
async fn mapping_repository_scopes() {
    let (fixture, pool) = database().await;
    let source = mapping_source(Some(pool.clone()));
    assert_eq!(
        get_jwt_key_mapping_object("group", "dev", Some("issuer"), &source)
            .await
            .unwrap()
            .as_deref(),
        Some("scoped")
    );
    assert_eq!(
        get_jwt_key_mapping_object("group", "dev", None, &source)
            .await
            .unwrap()
            .as_deref(),
        Some("global")
    );
    assert!(
        get_jwt_key_mapping_object("group", "dev", Some("other"), &source)
            .await
            .unwrap()
            .is_none()
    );
    let rows = source
        .mappings_for_tokens(&["scoped".to_owned()])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].token, "scoped");
    assert_eq!(rows[0].jwt_issuer, "issuer");
    assert_eq!(rows[0].jwt_claim_name, "group");
    assert_eq!(rows[0].jwt_claim_value, "dev");
    source.tasks.close();
    source.tasks.wait().await;
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn mapping_database_failure() {
    let source = mapping_source(None);
    assert!(source.mappings_for_tokens(&[]).await.unwrap().is_empty());
    let error = source
        .mappings_for_tokens(&["token".to_owned()])
        .await
        .unwrap_err();
    let JwtError::Lookup(DbLookupError::Database(fault)) = error else {
        panic!("database failure expected");
    };
    // B872's shared classification calls a database that is not connected a transport fault
    assert_eq!(fault.error_type, ErrorType::Connect);
    assert!(!fault.message.is_empty());
    get_jwt_key_mapping_object("group", "dev", None, &source)
        .await
        .unwrap_err();
}

#[rstest]
#[case::data("SELECT 1 / 0", false)]
#[case::transport(
    "DO $$ BEGIN RAISE EXCEPTION 'lost' USING ERRCODE = '08006'; END $$",
    true
)]
#[tokio::test]
async fn driver_sqlstate(#[case] sql: &str, #[case] transport: bool) {
    let (fixture, pool) = database().await;
    let client = pool.get().await.unwrap();
    let driver = client.batch_execute(sql).await.unwrap_err();
    let source = FakeSource::new(vec![Err(KeyReadError::Database(DatabaseFailure::Driver(
        Arc::new(DriverError { driver }),
    )))]);
    let error = reader(source, None)
        .fetch("hash", false, None)
        .await
        .unwrap_err();
    assert_eq!(
        matches!(error, KeyLookupError::Lookup(DbLookupError::Database(_))),
        transport
    );
    drop(client);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn driver_closed_connection() {
    let (fixture, pool) = database().await;
    let (client, connection) = fixture.options.config.connect(NoTls).await.unwrap();
    let tasks = TaskTracker::new();
    let handle = tasks.spawn(connection);
    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());
    let driver = client.simple_query("SELECT 1").await.unwrap_err();
    assert!(driver.is_closed());
    let source = FakeSource::new(vec![Err(KeyReadError::Database(DatabaseFailure::Driver(
        Arc::new(DriverError { driver }),
    )))]);
    let error = reader(source, None)
        .fetch("hash", false, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        KeyLookupError::Lookup(DbLookupError::Database(_))
    ));
    drop(client);
    pool.close();
    fixture.close_async().await.unwrap();
}

fn tokens(rows: &[JwtMappingRow]) -> Vec<&str> {
    rows.iter().map(|row| row.token.as_str()).collect()
}

#[tokio::test]
async fn jwt_mappings_fall_back_to_the_writer_when_the_reader_is_unavailable() {
    let (writer_fixture, writer) = database().await;
    let (reader_fixture, reader) = database_with(REPLICA_SCHEMA).await;
    let mut source = mapping_source(None);
    source.stores = RoutedStores {
        writer: Arc::new(PostgresStore {
            pool: Some(writer.clone()),
        }),
        reader: Arc::new(PostgresStore {
            pool: Some(reader.clone()),
        }),
        availability: Arc::new(Availability::default()),
    };
    let wanted = ["replica".to_owned(), "scoped".to_owned()];
    let routed = get_jwt_key_mapping_object("group", "dev", Some("issuer"), &source).await;
    assert_eq!(routed.unwrap().as_deref(), Some("replica"));
    let replica_rows = source.mappings_for_tokens(&wanted).await.unwrap();
    assert_eq!(tokens(&replica_rows), ["replica"]);
    source
        .stores
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let fallback = get_jwt_key_mapping_object("group", "dev", Some("issuer"), &source).await;
    assert_eq!(fallback.unwrap().as_deref(), Some("scoped"));
    let writer_rows = source.mappings_for_tokens(&wanted).await.unwrap();
    assert_eq!(tokens(&writer_rows), ["scoped"]);
    source.tasks.close();
    source.tasks.wait().await;
    writer.close();
    reader.close();
    writer_fixture.close_async().await.unwrap();
    reader_fixture.close_async().await.unwrap();
}
