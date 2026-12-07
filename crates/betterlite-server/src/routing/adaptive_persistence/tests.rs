#![cfg(test)]

use std::sync::Arc;

use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_router::adaptive_classification::request_type::RequestType;
use betterlite_router::adaptive_persistence::key::{SessionKey, StateKey};
use betterlite_router::adaptive_persistence::store::{
    AdaptiveStore as _, SessionValues, StateDelta,
};
use betterlite_router::bandit_math::BanditCell;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;

use super::{AdaptiveStoreError, PostgresAdaptiveStore};

const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_AdaptiveRouterState" (
    router_name      TEXT NOT NULL,
    request_type     TEXT NOT NULL,
    model_name       TEXT NOT NULL,
    alpha            DOUBLE PRECISION NOT NULL,
    beta             DOUBLE PRECISION NOT NULL,
    total_samples    INTEGER NOT NULL DEFAULT 0,
    last_updated_at  TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (router_name, request_type, model_name)
);
CREATE TABLE "LiteLLM_AdaptiveRouterSession" (
    session_id              TEXT NOT NULL,
    router_name             TEXT NOT NULL,
    model_name              TEXT NOT NULL,
    classified_type         TEXT NOT NULL,
    misalignment_count      INTEGER NOT NULL DEFAULT 0,
    stagnation_count        INTEGER NOT NULL DEFAULT 0,
    disengagement_count     INTEGER NOT NULL DEFAULT 0,
    satisfaction_count      INTEGER NOT NULL DEFAULT 0,
    failure_count           INTEGER NOT NULL DEFAULT 0,
    loop_count              INTEGER NOT NULL DEFAULT 0,
    exhaustion_count        INTEGER NOT NULL DEFAULT 0,
    last_user_content       TEXT,
    last_assistant_content  TEXT,
    tool_call_history       JSONB NOT NULL DEFAULT '[]',
    pending_tool_calls      JSONB NOT NULL DEFAULT '{}',
    turn_count              INTEGER NOT NULL DEFAULT 0,
    last_processed_turn     INTEGER NOT NULL DEFAULT -1,
    clean_credit_awarded    BOOLEAN NOT NULL DEFAULT FALSE,
    terminal_status         INTEGER,
    last_activity_at        TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (session_id, router_name, model_name)
);
"#;

const INSERT_STATE_SQL: &str = r#"INSERT INTO "LiteLLM_AdaptiveRouterState"
    (router_name, request_type, model_name, alpha, beta, total_samples) VALUES ($1, $2, $3, $4, $5, 0)"#;
const INSERT_SESSION_SQL: &str = r#"INSERT INTO "LiteLLM_AdaptiveRouterSession"
    (session_id, router_name, model_name, classified_type, last_user_content)
    VALUES ($1, $2, $3, 'general', 'private text')"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    fixture: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
}

impl Database {
    async fn start(schema: Option<&str>) -> Self {
        let url = Environment::parse_from(["adaptive-persistence-tests"])
            .url
            .map(SecretString::from);
        let statements = schema.map_or_else(Vec::new, |sql| vec![sql.to_owned()]);
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the database fixture");
        let manager = Manager::new(
            fixture
                .options
                .url
                .expose_secret()
                .parse()
                .expect("the database url"),
            NoTls,
        );
        let pool = Pool::builder(manager)
            .max_size(4)
            .build()
            .expect("the database pool");
        Self {
            fixture,
            pool: pool.clone(),
            store: PostgresStore { pool: Some(pool) },
        }
    }

    fn adapter(&self) -> PostgresAdaptiveStore {
        PostgresAdaptiveStore {
            store: Arc::new(self.store.clone()),
        }
    }

    async fn execute(&self, statement: &str, parameters: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.expect("a fixture connection");
        client
            .execute(statement, parameters)
            .await
            .expect("the statement runs");
    }

    async fn state_row(&self, router: &str, request_type: &str, model: &str) -> StateValues {
        let client = self.pool.get().await.expect("a fixture connection");
        let row = client
            .query_one(
                r#"SELECT alpha, beta, total_samples FROM "LiteLLM_AdaptiveRouterState"
                WHERE router_name = $1 AND request_type = $2 AND model_name = $3"#,
                &[&router, &request_type, &model],
            )
            .await
            .expect("the state row exists");
        StateValues {
            alpha: row.try_get("alpha").expect("alpha"),
            beta: row.try_get("beta").expect("beta"),
            total_samples: row.try_get("total_samples").expect("total_samples"),
        }
    }

    async fn session_row(&self, key: &SessionKey) -> SessionValuesRow {
        let client = self.pool.get().await.expect("a fixture connection");
        let row = client
            .query_one(
                r#"SELECT session_id, router_name, model_name, misalignment_count, turn_count,
                last_processed_turn, clean_credit_awarded, terminal_status, last_user_content,
                last_assistant_content, tool_call_history::text AS tool_call_history
                FROM "LiteLLM_AdaptiveRouterSession"
                WHERE session_id = $1 AND router_name = $2 AND model_name = $3"#,
                &[&key.session_id, &key.router_name, &key.model_name],
            )
            .await
            .expect("the session row exists");
        SessionValuesRow {
            session_id: row.try_get("session_id").expect("session_id"),
            router_name: row.try_get("router_name").expect("router_name"),
            model_name: row.try_get("model_name").expect("model_name"),
            misalignment_count: row.try_get("misalignment_count").expect("misalignment"),
            turn_count: row.try_get("turn_count").expect("turn_count"),
            last_processed_turn: row.try_get("last_processed_turn").expect("last turn"),
            clean_credit_awarded: row.try_get("clean_credit_awarded").expect("credit"),
            terminal_status: row.try_get("terminal_status").expect("terminal status"),
            last_user_content: row.try_get("last_user_content").expect("user content"),
            last_assistant_content: row.try_get("last_assistant_content").expect("assistant"),
            tool_call_history: row.try_get("tool_call_history").expect("tool history"),
        }
    }

    async fn count(&self, table: &str) -> i64 {
        let client = self.pool.get().await.expect("a fixture connection");
        let statement = format!("SELECT COUNT(*)::bigint AS count FROM \"{table}\"");
        let row = client
            .query_one(&statement, &[])
            .await
            .expect("the count runs");
        row.try_get("count").expect("count")
    }

    async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

#[derive(Debug, PartialEq)]
struct StateValues {
    alpha: f64,
    beta: f64,
    total_samples: i32,
}

#[derive(Debug, PartialEq)]
struct SessionValuesRow {
    session_id: String,
    router_name: String,
    model_name: String,
    misalignment_count: i32,
    turn_count: i32,
    last_processed_turn: i32,
    clean_credit_awarded: bool,
    terminal_status: Option<i32>,
    last_user_content: Option<String>,
    last_assistant_content: Option<String>,
    tool_call_history: String,
}

fn state_key(model: &str) -> StateKey {
    StateKey::new("probe", RequestType::General, model)
}

fn session_key(session: &str) -> SessionKey {
    SessionKey::new(session, "probe", "fast")
}

fn delta(alpha: f64, beta: f64) -> StateDelta {
    StateDelta {
        cell: BanditCell::new(alpha, beta).expect("a finite cell"),
        samples: 1,
    }
}

fn session_values(turn_count: i64, misalignment: i64, terminal: Option<i64>) -> SessionValues {
    SessionValues {
        classified_type: RequestType::CodeGeneration,
        misalignment_count: misalignment,
        stagnation_count: 2,
        disengagement_count: 3,
        satisfaction_count: 4,
        failure_count: 5,
        loop_count: 6,
        exhaustion_count: 7,
        turn_count,
        last_processed_turn: turn_count.saturating_sub(1),
        clean_credit_awarded: true,
        terminal_status: terminal,
    }
}

#[tokio::test]
async fn two_writers_increment_the_same_row() {
    let database = Database::start(Some(SCHEMA)).await;
    let adapter = database.adapter();
    let key = state_key("fast");
    let (first, second) = tokio::join!(
        adapter.increment_state(&key, delta(1.0, 0.0)),
        adapter.increment_state(&key, delta(2.0, 2.5)),
    );
    first.expect("the first increment");
    second.expect("the second increment");
    assert_eq!(
        database.state_row("probe", "general", "fast").await,
        StateValues {
            alpha: 3.0,
            beta: 2.5,
            total_samples: 2,
        }
    );
    database.close().await;
}

#[tokio::test]
async fn the_first_increment_creates_the_row() {
    let database = Database::start(Some(SCHEMA)).await;
    let adapter = database.adapter();
    adapter
        .increment_state(&state_key("fast"), delta(0.5, 1.25))
        .await
        .expect("the first increment");
    assert_eq!(
        database.state_row("probe", "general", "fast").await,
        StateValues {
            alpha: 0.5,
            beta: 1.25,
            total_samples: 1,
        }
    );
    database.close().await;
}

#[tokio::test]
async fn state_rows_are_scoped_to_the_router() {
    let database = Database::start(Some(SCHEMA)).await;
    database
        .execute(
            INSERT_STATE_SQL,
            &[&"probe", &"general", &"smart", &1.0_f64, &0.0_f64],
        )
        .await;
    database
        .execute(
            INSERT_STATE_SQL,
            &[&"probe", &"code_generation", &"fast", &2.0_f64, &1.0_f64],
        )
        .await;
    database
        .execute(
            INSERT_STATE_SQL,
            &[&"other", &"general", &"fast", &9.0_f64, &9.0_f64],
        )
        .await;
    let rows = database
        .adapter()
        .find_state_rows("probe")
        .await
        .expect("the rows load");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].request_type, "code_generation");
    assert_eq!(rows[0].model_name, "fast");
    assert_eq!(rows[1].request_type, "general");
    assert_eq!(rows[1].model_name, "smart");
    database.close().await;
}

#[tokio::test]
async fn session_upserts_leave_the_transcript_alone() {
    let database = Database::start(Some(SCHEMA)).await;
    let key = session_key("s1");
    let adapter = database.adapter();
    adapter
        .upsert_session(&key, &session_values(1, 0, None))
        .await
        .expect("the first upsert");
    adapter
        .upsert_session(&key, &session_values(2, 3, Some(429)))
        .await
        .expect("the second upsert");
    let row = database.session_row(&key).await;
    assert_eq!(row.session_id, "s1");
    assert_eq!(row.router_name, "probe");
    assert_eq!(row.model_name, "fast");
    assert_eq!(row.misalignment_count, 3_i32);
    assert_eq!(row.turn_count, 2_i32);
    assert_eq!(row.last_processed_turn, 1_i32);
    assert!(row.clean_credit_awarded);
    assert_eq!(row.terminal_status, Some(429_i32));
    assert_eq!(row.last_user_content, None);
    assert_eq!(row.last_assistant_content, None);
    assert_eq!(row.tool_call_history, "[]");
    assert_eq!(database.count("LiteLLM_AdaptiveRouterSession").await, 1);
    database.close().await;
}

#[tokio::test]
async fn a_session_upsert_keeps_the_compound_id() {
    let database = Database::start(Some(SCHEMA)).await;
    database
        .execute(INSERT_SESSION_SQL, &[&"s1", &"probe", &"fast"])
        .await;
    let key = session_key("s1");
    database
        .adapter()
        .upsert_session(&key, &session_values(4, 1, None))
        .await
        .expect("the upsert");
    let row = database.session_row(&key).await;
    assert_eq!(row.session_id, "s1");
    assert_eq!(row.router_name, "probe");
    assert_eq!(row.model_name, "fast");
    assert_eq!(row.turn_count, 4_i32);
    assert_eq!(row.last_user_content, Some("private text".to_owned()));
    assert_eq!(database.count("LiteLLM_AdaptiveRouterSession").await, 1);
    database.close().await;
}

#[tokio::test]
async fn an_integer_overflow_is_refused_before_the_write() {
    let database = Database::start(Some(SCHEMA)).await;
    let key = session_key("s1");
    let error = database
        .adapter()
        .upsert_session(&key, &session_values(i64::MAX, 0, None))
        .await
        .expect_err("the turn count overflows");
    assert!(matches!(
        error,
        AdaptiveStoreError::IntegerOverflow {
            column: "turn_count"
        }
    ));
    assert_eq!(database.count("LiteLLM_AdaptiveRouterSession").await, 0);
    database.close().await;
}

#[tokio::test]
async fn a_missing_table_is_a_database_error() {
    let database = Database::start(None).await;
    let error = database
        .adapter()
        .find_state_rows("probe")
        .await
        .expect_err("the table is missing");
    assert!(matches!(
        error,
        AdaptiveStoreError::Database(DbError::SqlState { .. })
    ));
    database.close().await;
}

#[tokio::test]
async fn negative_and_optional_columns_round_trip() {
    let database = Database::start(Some(SCHEMA)).await;
    let key = session_key("s1");
    database
        .adapter()
        .upsert_session(&key, &session_values(0, -2, Some(-1)))
        .await
        .expect("the upsert");
    let row = database.session_row(&key).await;
    assert_eq!(row.misalignment_count, -2_i32);
    assert_eq!(row.last_processed_turn, -1_i32);
    assert_eq!(row.terminal_status, Some(-1_i32));
    database.close().await;
}
