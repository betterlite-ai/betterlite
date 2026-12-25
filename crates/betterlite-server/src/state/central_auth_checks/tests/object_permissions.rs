use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::model_registration::JsonObject;
use deadpool_postgres::{Manager, Pool};
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use super::{budget_config, key_with_object_permission};
use crate::routes::tests::state_for;
use crate::state::central_auth_checks::CentralPorts;

// the ports over a pool nothing listens on, so any row read they make fails
fn unreachable_ports() -> (Pool, Arc<CentralPorts>) {
    let manager = Manager::new(
        "postgresql://postgres:postgres@127.0.0.1:1/postgres"
            .parse()
            .expect("the unreachable URL parses"),
        NoTls,
    );
    let pool = Pool::builder(manager)
        .max_size(1)
        .build()
        .expect("the unreachable pool builds");
    let store = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let state = state_for(&budget_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(
            &state,
            || Some(RoutedStores::writer_only(Arc::clone(&store))),
            &tasks,
        )
        .expect("the shared ports build over the unreachable store");
    (pool, ports)
}

// LiteLLM reads the permission row only once the request names a vector store and an object carries a permission id, so an unreachable pool must not fail a request that runs none
#[tokio::test]
async fn collaborators_skip_the_vector_store_read_without_a_store_id() {
    let (pool, ports) = unreachable_ports();
    let token = key_with_object_permission("perm-1");
    let without_store: JsonObject =
        serde_json::from_str(r#"{"model":"gpt-4o-mini"}"#).expect("a request body");
    ports
        .collaborators
        .resources
        .check_vector_stores(&without_store, Some(&token), None)
        .await
        .expect("a request with no vector store id skips the row read");
    let without_permission: JsonObject =
        serde_json::from_str(r#"{"retrieval_config":{"vector_store_id":"vs-1"}}"#)
            .expect("a request body");
    ports
        .collaborators
        .resources
        .check_vector_stores(&without_permission, None, None)
        .await
        .expect("a request whose object carries no permission id skips the row read");
    pool.close();
}
