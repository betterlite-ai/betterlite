use super::{EXECUTED, assert_error, models, send};
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;
use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::SecretString;
use std::sync::Arc;
use tokio_postgres::NoTls;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[tokio::test]
async fn seeded_executed_cancel() {
    let url = Environment::parse_from(["cancel"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .max_size(4)
        .build()
        .unwrap();
    let id = URL_SAFE_NO_PAD.encode(EXECUTED);
    let client = pool.get().await.unwrap();
    let insert = r#"INSERT INTO "LiteLLM_ManagedObjectTable"
        (id, unified_object_id, model_object_id, file_object, file_purpose, status, updated_at)
        VALUES ('cancel', $1, 'batch_a', '{"id":"batch_a","status":"in_progress"}',
            'batch', 'in_progress', '2026-01-01 00:00:00')"#;
    client.execute(insert, &[&id]).await.unwrap();
    let server = connected(pool);
    let path = format!("/batches/{id}/cancel");
    let response = send(server, &path, "", "").await;
    let message = assert_error(response, StatusCode::BAD_REQUEST, "invalid_request_error").await;
    assert!(message.contains("DATABASE_URL"));
    let row = client
        .query_one(
            r#"SELECT status FROM "LiteLLM_ManagedObjectTable" WHERE id='cancel'"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "in_progress");
}

fn connected(pool: Pool) -> Arc<ServerState> {
    let config = models("http://127.0.0.1:1/v1");
    let (executor, mut memory) = executor_and_shared(&config);
    memory.db = Some(Arc::new(PostgresStore { pool: Some(pool) }));
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ));
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}
