use std::sync::Arc;

use betterlite_db::spend_log_storage::rows::QueuePosition;
use betterlite_db::spend_queues::entity::EntityType;

use super::lifespan_cases::{
    base_config, close_database, lifespan_inputs, open_seeded_database, run_shutdown,
    startup_database_environment,
};
use super::support::{batch_execute, detached_startup, provision, query_value};
use crate::background_jobs::adapters::spend_flush::tests::queue_spend;
use crate::background_jobs::adapters::spend_flush::tests::support::SEED_SQL;
use crate::background_jobs::adapters::spend_logs::tests::spend_log_row;
use crate::lifespan::LifespanInputs;
use crate::lifespan::ports::{Env, RealProxyServe};
use crate::lifespan::startup as startup_lifespan;
use crate::proxy_cli::deps::production_parts;

const KEY_SPEND: &str = r#"SELECT spend::text FROM "LiteLLM_VerificationToken" WHERE token = $1"#;
const LOGGED: &str = r#"SELECT count(*) FROM "LiteLLM_SpendLogs" WHERE request_id = $1"#;

// production_parts' own startup and shutdown, so start and stop meet over the one slot the parts share
fn production_inputs(environment: Env) -> LifespanInputs {
    let parts = production_parts(Arc::new(RealProxyServe));
    let mut inputs = lifespan_inputs(base_config(), environment, Arc::new(detached_startup()));
    inputs.startup = parts.startup.expect("the production startup");
    inputs.shutdown = parts.shutdown.expect("the production shutdown");
    inputs
}

#[tokio::test]
async fn production_spend_runtime_attaches_the_shared_values() {
    let fixture = provision().await;
    let mut inputs = production_inputs(startup_database_environment(&fixture));
    let started = startup_lifespan::start(&mut inputs).await.unwrap().started;
    let runtime = started.spend_runtime.get().expect("the installed runtime");
    let database = started.database.as_ref().expect("the opened database");
    let attached = runtime.flush.lock().unwrap().as_ref().map(Arc::clone);
    let flush = attached.expect("the attached flush parts");
    assert!(Arc::ptr_eq(&flush.store, &database.store));
    assert!(Arc::ptr_eq(&flush.user_api_keys, &started.auth_cache.cache));
    assert!(Arc::ptr_eq(
        &flush.spend_counters,
        &started.spend_counter_cache
    ));
    assert!(runtime.spend_logs.is_some());
    run_shutdown(&inputs, started).await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn production_spend_stop_drains_queued_spend() {
    let fixture = provision().await;
    let environment = startup_database_environment(&fixture);
    let mut inputs = production_inputs(environment.clone());
    let started = startup_lifespan::start(&mut inputs).await.unwrap().started;
    let database = started.database.as_ref().expect("the opened database");
    batch_execute(&database.store, SEED_SQL).await;
    let runtime = started.spend_runtime.get().expect("the installed runtime");
    queue_spend(runtime, EntityType::Key, "k1").await;
    runtime
        .logs
        .enqueue(&[spend_log_row("req-stop")], QueuePosition::Tail);
    run_shutdown(&inputs, started).await;
    let reopened = open_seeded_database(&environment).await;
    let store = &reopened.handle.store;
    let spend: String = query_value(store, KEY_SPEND, "k1").await;
    assert_eq!(spend, "1.5");
    let logged: i64 = query_value(store, LOGGED, "req-stop").await;
    assert_eq!(logged, 1);
    close_database(reopened).await;
    fixture.close_async().await.unwrap();
}
