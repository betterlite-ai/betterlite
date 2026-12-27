#![cfg(test)]

use tokio_postgres::error::{DbError, SqlState};

use super::{BASELINE, LENS_TABLES};
use crate::connection::PostgresFixture;
use crate::pinned_schema;
use crate::tests::{connect_client, fixture_scalar, postgres_url};

const LENS_COLUMNS: &str = r#"SELECT string_agg(concat_ws(' ', table_name, column_name, data_type, datetime_precision, is_nullable, column_default), ', ' ORDER BY table_name::text COLLATE "C", ordinal_position) FROM information_schema.columns WHERE table_schema = current_schema() AND table_name IN ('LiteLLM_Lens', 'LiteLLM_LensRun', 'LiteLLM_LensWorker')"#;

const LENS_INDEXES: &str = r#"SELECT string_agg(indexdef, '; ' ORDER BY indexname::text COLLATE "C") FROM pg_indexes WHERE schemaname = current_schema() AND tablename IN ('LiteLLM_Lens', 'LiteLLM_LensRun', 'LiteLLM_LensWorker')"#;

const PINNED_COLUMNS: &str = "LiteLLM_Lens id text NO, LiteLLM_Lens version integer NO 0, LiteLLM_Lens data jsonb NO, \
    LiteLLM_LensRun id text NO, LiteLLM_LensRun lens_id text NO, LiteLLM_LensRun created_at timestamp without time zone 3 NO, LiteLLM_LensRun data jsonb NO, \
    LiteLLM_LensWorker id text NO, LiteLLM_LensWorker token_hash text NO, LiteLLM_LensWorker data jsonb NO";

const COUNT_LENSES: &str = r#"SELECT count(*) FROM "LiteLLM_Lens""#;

const STORE_RUNS: &str = r#"WITH stored AS (INSERT INTO "LiteLLM_LensRun" (id, lens_id, created_at, data) VALUES ('exact', 'lens', '2026-10-01T12:34:56.789Z'::text::timestamp, '{}'), ('finer', 'lens', '2026-10-01T12:34:56.7896Z'::text::timestamp, '{}') RETURNING id) SELECT count(*) FROM stored"#;

async fn lens_fixture() -> PostgresFixture {
    PostgresFixture::provision_with_statements(
        Some(&postgres_url()),
        vec![BASELINE.to_owned(), LENS_TABLES.to_owned()],
    )
    .resolve()
    .await
    .unwrap()
}

#[tokio::test]
async fn lens_tables_match_pin() {
    let supplement = lens_fixture().await;
    let pinned = PostgresFixture::provision_with_statements(
        Some(&postgres_url()),
        pinned_schema::statements().await.unwrap(),
    )
    .resolve()
    .await
    .unwrap();
    let columns: String = fixture_scalar(&supplement, LENS_COLUMNS).await;
    let indexes: String = fixture_scalar(&supplement, LENS_INDEXES).await;
    let pinned_columns: String = fixture_scalar(&pinned, LENS_COLUMNS).await;
    let pinned_indexes: String = fixture_scalar(&pinned, LENS_INDEXES).await;
    supplement.close_async().await.unwrap();
    pinned.close_async().await.unwrap();
    assert_eq!(columns, PINNED_COLUMNS);
    assert_eq!(columns, pinned_columns);
    assert_eq!(indexes, pinned_indexes);
    assert!(
        indexes.contains(r#"CREATE INDEX "LiteLLM_LensRun_lens_id_created_at_idx" ON "#),
        "{indexes}"
    );
    assert!(
        indexes.contains(r#""LiteLLM_LensRun" USING btree (lens_id, created_at)"#),
        "{indexes}"
    );
}

#[tokio::test]
async fn lens_token_hash_is_unique() {
    let fixture = lens_fixture().await;
    let (client, mut driver) = connect_client(&fixture.options.url).await;
    client
        .batch_execute(r#"INSERT INTO "LiteLLM_LensWorker" (id, token_hash, data) VALUES ('first', 'shared-hash', '{}')"#)
        .await
        .unwrap();
    let duplicate = client
        .batch_execute(r#"INSERT INTO "LiteLLM_LensWorker" (id, token_hash, data) VALUES ('second', 'shared-hash', '{}')"#)
        .await
        .unwrap_err();
    let stored: i64 = client
        .query_one(r#"SELECT count(*) FROM "LiteLLM_LensWorker""#, &[])
        .await
        .unwrap()
        .get(0);
    drop(client);
    driver.join_next().await.unwrap().unwrap();
    fixture.close_async().await.unwrap();
    assert_eq!(duplicate.code(), Some(&SqlState::UNIQUE_VIOLATION));
    assert_eq!(
        duplicate.as_db_error().and_then(DbError::constraint),
        Some("LiteLLM_LensWorker_token_hash_key")
    );
    assert_eq!(stored, 1);
}

#[tokio::test]
async fn lens_history_keeps_milliseconds() {
    let fixture = lens_fixture().await;
    // LiteLLM archives a job with (job->>'created_at')::timestamp, so the ISO text keeps its zone suffix
    let inserted: i64 = fixture_scalar(&fixture, STORE_RUNS).await;
    let stored: String = fixture_scalar(&fixture, r#"SELECT string_agg(to_char(created_at, 'YYYY-MM-DD HH24:MI:SS.US'), ',' ORDER BY id) FROM "LiteLLM_LensRun""#).await;
    fixture.close_async().await.unwrap();
    assert_eq!(inserted, 2);
    assert_eq!(
        stored,
        "2026-10-01 12:34:56.789000,2026-10-01 12:34:56.790000"
    );
}

#[tokio::test]
async fn lens_databases_are_independent() {
    let first = lens_fixture().await;
    let second = lens_fixture().await;
    let version: i32 = fixture_scalar(
        &first,
        r#"INSERT INTO "LiteLLM_Lens" (id, data) VALUES ('lens-one', '{}') RETURNING version"#,
    )
    .await;
    let written: i64 = fixture_scalar(&first, COUNT_LENSES).await;
    let absent: i64 = fixture_scalar(&second, COUNT_LENSES).await;
    first.close_async().await.unwrap();
    second.close_async().await.unwrap();
    assert_eq!((version, written, absent), (0_i32, 1_i64, 0_i64));
}
