use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::SecretString;
use tokio_postgres::NoTls;

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

// the unified id the seeded file mapping hands back for the provider's raw input file id
pub(super) const MANAGED_INPUT: &str = "managed-file-in";

// a completed managed batch row for the addressed unified id, which only the enterprise hook would read
const OBJECT_ROW: &str = r#"INSERT INTO "LiteLLM_ManagedObjectTable" (id, unified_object_id, model_object_id, file_object, file_purpose, status, updated_at) VALUES ('managed-batch', $1, 'batch_a', '{"id":"batch_a","object":"batch","endpoint":"/v1/chat/completions","input_file_id":"file-in","completion_window":"24h","status":"completed","created_at":1700000000}', 'batch', 'completed', '2026-01-01 00:00:00')"#;

// one managed file mapping for the raw input id, and none for the output id
const FILE_ROW: &str = r#"INSERT INTO "LiteLLM_ManagedFileTable" (id, unified_file_id, model_mappings, flat_model_file_ids, updated_at) VALUES ('managed-input', 'managed-file-in', '{"deploy_a":"file-in"}', ARRAY['file-in'], '2026-01-01 00:00:00')"#;

const MANAGED_ROWS: &str = r#"SELECT row_to_json(o)::text FROM "LiteLLM_ManagedObjectTable" o UNION ALL SELECT row_to_json(f)::text FROM "LiteLLM_ManagedFileTable" f ORDER BY 1"#;

#[derive(Parser)]
struct PostgresEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

// the pinned LiteLLM schema, since every reader the request reaches now finds a database
pub(in crate::api) async fn database() -> (PostgresFixture, Pool) {
    let url = PostgresEnvironment::parse_from(["batch-read-routes-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements()
        .await
        .expect("the pinned schema reads");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("the batch read database provisions");
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager)
        .max_size(4)
        .build()
        .expect("the batch read pool builds");
    (fixture, pool)
}

// the routed server with the fixture as its one store, the store ensure_batch_response_managed_file_ids reads
pub(in crate::api) fn routed_server(config: &Config, pool: Pool) -> Arc<ServerState> {
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let model_cost = Arc::clone(&executor.model_cost);
    let mut memory = shared(model_cost, executor.client.clone(), BTreeMap::new()).unwrap();
    memory.db = Some(Arc::new(PostgresStore { pool: Some(pool) }));
    let server = Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(memory),
    ));
    let construction = RouterConstruction::default();
    let installed = server
        .shared
        .router
        .install_from_config(config, false, construction);
    assert!(installed.unwrap(), "the config lists models");
    server
}

pub(in crate::api) async fn seed_managed(pool: &Pool, batch_id: &str) {
    let client = pool.get().await.expect("a fixture session");
    client
        .execute(OBJECT_ROW, &[&batch_id])
        .await
        .expect("the managed batch row inserts");
    client
        .execute(FILE_ROW, &[])
        .await
        .expect("the managed file row inserts");
}

// every managed object and file row as JSON text, so a test sees any row the route writes or adds
pub(in crate::api) async fn managed_rows(pool: &Pool) -> Vec<String> {
    let client = pool.get().await.expect("a fixture session");
    let rows = client
        .query(MANAGED_ROWS, &[])
        .await
        .expect("the managed rows read");
    rows.iter().map(|row| row.get::<_, String>(0)).collect()
}
