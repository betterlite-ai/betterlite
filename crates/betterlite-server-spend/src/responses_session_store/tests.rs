#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_session_history::SessionLog;
use betterlite_core::api::responses_session_history::SpendLogQuery as _;
use betterlite_core::api::responses_session_history::query::SESSION_SQL;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;
use tokio_postgres::{Config, NoTls};

use super::PostgresSessionLogs;

const SCHEMA: &str = r#"CREATE TABLE "LiteLLM_SpendLogs" (
    request_id TEXT NOT NULL PRIMARY KEY,
    session_id TEXT,
    "endTime" TIMESTAMP(3) NOT NULL,
    spend DOUBLE PRECISION NOT NULL DEFAULT 0,
    proxy_server_request JSONB,
    metadata JSONB,
    response JSONB
);"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Seeded {
    fixture: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
}

async fn seeded(rows: &str) -> Seeded {
    let url = Environment::parse_from(["responses-session-store-tests"])
        .url
        .map(SecretString::from);
    let statements = format!("{SCHEMA}\n{rows}");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![statements])
        .resolve()
        .await
        .expect("the postgres fixture");
    let config: Config = fixture
        .options
        .url
        .expose_secret()
        .parse()
        .expect("the fixture URL parses");
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(2)
        .build()
        .expect("the postgres pool");
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    Seeded {
        fixture,
        pool,
        store,
    }
}

async fn finish(seeded: Seeded) {
    seeded.pool.close();
    seeded
        .fixture
        .close_async()
        .await
        .expect("the fixture closes");
}

fn json(text: &str) -> Json {
    let stored: JsonValue = serde_json::from_str(text).expect("the expected JSON parses");
    serde_json::from_value(stored).expect("the expected JSON converts")
}

#[tokio::test]
async fn session_logs_return_the_session_in_end_time_order() {
    let seeded = seeded(
        r#"INSERT INTO "LiteLLM_SpendLogs"
            (request_id, session_id, "endTime", spend, proxy_server_request, metadata, response)
        VALUES
            ('req-late', 's1', '2025-01-01 10:00:02', 0.0125, '{"model":"m2"}', '{"score":0.25,"step":2}', '{"id":"resp-2"}'),
            ('req-early', 's1', '2025-01-01 10:00:01', 0, '{"model":"m1"}', '{"step":1}', '{"id":"resp-1"}'),
            ('req-other', 's2', '2025-01-01 08:00:00', 0, '{"model":"m3"}', '{"step":3}', '{"id":"resp-3"}');"#,
    )
    .await;
    let logs = PostgresSessionLogs {
        store: seeded.store.clone(),
    }
    .session_logs(SESSION_SQL, "req-early")
    .await
    .expect("the session rows are read");
    assert_eq!(logs.len(), 2);
    assert_eq!(logs[0].session_id.as_deref(), Some("s1"));
    assert_eq!(logs[1].session_id.as_deref(), Some("s1"));
    assert_early_row(&logs[0]);
    assert_late_row(&logs[1]);
    finish(seeded).await;
}

fn assert_early_row(log: &SessionLog) {
    assert_eq!(log.proxy_server_request, Some(json(r#"{"model":"m1"}"#)));
    assert_eq!(log.metadata, Some(json(r#"{"step":1}"#)));
    assert_eq!(log.response, Some(json(r#"{"id":"resp-1"}"#)));
    assert_eq!(log.columns.len(), 1);
    assert_eq!(
        log.columns.get("request_id"),
        Some(&Json::Text("req-early".to_owned()))
    );
}

fn assert_late_row(log: &SessionLog) {
    assert_eq!(log.proxy_server_request, Some(json(r#"{"model":"m2"}"#)));
    assert_eq!(
        log.metadata,
        Some(Json::Object(IndexMap::from([
            (
                "score".to_owned(),
                Json::Number(Number::from_f64(0.25).unwrap()),
            ),
            ("step".to_owned(), Json::Number(Number::from(2_u64))),
        ])))
    );
    assert_eq!(log.response, Some(json(r#"{"id":"resp-2"}"#)));
    assert_eq!(
        log.columns.get("request_id"),
        Some(&Json::Text("req-late".to_owned()))
    );
}

#[tokio::test]
async fn session_logs_keep_a_json_string_as_text() {
    let seeded = seeded(
        r#"INSERT INTO "LiteLLM_SpendLogs"
            (request_id, session_id, "endTime", proxy_server_request, metadata, response)
        VALUES
            ('req-text', 's-text', '2025-01-01 00:00:00', '"{\"input\":\"hi\"}"', '"plain text"', 'null'),
            ('req-null', 's-text', '2025-01-01 00:00:01', NULL, NULL, NULL);"#,
    )
    .await;
    let logs = PostgresSessionLogs {
        store: seeded.store.clone(),
    }
    .session_logs(SESSION_SQL, "req-text")
    .await
    .expect("the session rows are read");
    assert_eq!(logs.len(), 2);
    assert_eq!(
        logs[0].proxy_server_request,
        Some(Json::Text(r#"{"input":"hi"}"#.to_owned()))
    );
    assert_eq!(logs[0].metadata, Some(Json::Text("plain text".to_owned())));
    assert_eq!(logs[0].response, Some(Json::Null));
    assert_eq!(logs[1].proxy_server_request, None);
    assert_eq!(logs[1].metadata, None);
    assert_eq!(logs[1].response, None);
    assert_eq!(
        logs[1].columns.get("request_id"),
        Some(&Json::Text("req-null".to_owned()))
    );
    finish(seeded).await;
}

#[tokio::test]
async fn session_logs_answer_empty_for_an_unknown_id() {
    let seeded = seeded(
        r#"INSERT INTO "LiteLLM_SpendLogs"
            (request_id, session_id, "endTime", proxy_server_request, metadata, response)
        VALUES
            ('req-known', 's1', '2025-01-01 00:00:00', '{}', '{}', '{}');"#,
    )
    .await;
    let logs = PostgresSessionLogs {
        store: seeded.store.clone(),
    }
    .session_logs(SESSION_SQL, "req-unknown")
    .await
    .expect("the session rows are read");
    assert_eq!(logs, Vec::<SessionLog>::new());
    finish(seeded).await;
}

#[tokio::test]
async fn session_logs_report_database_failures() {
    let seeded = seeded("").await;
    let session = PostgresSessionLogs {
        store: seeded.store.clone(),
    };
    let query_error = session
        .session_logs(r#"SELECT * FROM "NoSuchSpendLogs""#, "req-1")
        .await
        .expect_err("the missing table fails the query");
    assert!(matches!(query_error, TableError::Database(_)));
    let client = seeded.pool.get().await.expect("the pooled client");
    client
        .batch_execute(r#"ALTER TABLE "LiteLLM_SpendLogs" DROP COLUMN response"#)
        .await
        .expect("the column is dropped");
    client
        .batch_execute(
            r#"INSERT INTO "LiteLLM_SpendLogs" (request_id, session_id, "endTime") VALUES ('req-1', 's1', '2025-01-01 00:00:00')"#,
        )
        .await
        .expect("the row is inserted");
    drop(client);
    let column_error = session
        .session_logs(SESSION_SQL, "req-1")
        .await
        .expect_err("the missing column fails the row");
    assert!(matches!(column_error, TableError::Database(_)));
    let disconnected = PostgresSessionLogs {
        store: PostgresStore { pool: None },
    };
    let session_error = disconnected
        .session_logs(SESSION_SQL, "req-1")
        .await
        .expect_err("a store without a pool fails the session");
    assert!(matches!(session_error, TableError::Database(_)));
    finish(seeded).await;
}
