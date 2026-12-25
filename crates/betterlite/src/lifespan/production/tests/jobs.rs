use std::sync::Arc;

use betterlite_db::gateway_request_tracking::gateway_request_redis::GATEWAY_REQUESTS_JOB_NAME;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::key_rotation::registration::SCHEDULER_ID as KEY_ROTATION_JOB_ID;
use betterlite_server_management::ui_session_cleanup::CLEANUP_JOB_NAME;
use tokio::task::yield_now;

use super::lifespan_cases::{
    base_config, close_database, lifespan_inputs, open_seeded_database, run_shutdown,
    startup_database_environment,
};
use super::support::{detached_startup, environment_map, provision};
use crate::background_jobs::{
    ADD_DEPLOYMENT_JOB_ID, PERIODIC_RELOAD_JOB_ID, PROMETHEUS_BUDGET_JOB_ID,
    PROXY_WORKER_HEARTBEAT_JOB_ID, RELOAD_MCP_SERVERS_JOB_ID, RELOAD_SEARCH_TOOLS_JOB_ID,
    RESET_BUDGET_JOB_ID, SPEND_CAPTURE_CHECK_JOB_ID, UPDATE_DAILY_TAG_SPEND_JOB_ID,
    UPDATE_SPEND_JOB_ID,
};
use crate::lifespan::ports::Env;
use crate::lifespan::startup as startup_lifespan;

const HEARTBEAT_ROWS: &str = r#"SELECT COUNT(*) FROM "LiteLLM_ProxyWorkerHeartbeat""#;

fn jobs_environment(env: &mut Env) {
    env.extend(environment_map(&[
        ("SCHEDULED_JOB_SHUTDOWN_FINISH_TIMEOUT_SECONDS", "0"),
        ("SCHEDULED_JOB_SHUTDOWN_CANCEL_TIMEOUT_SECONDS", "0"),
        ("LITELLM_KEY_ROTATION_ENABLED", "true"),
        ("LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_ENABLED", "true"),
    ]));
}

async fn heartbeat_rows(store: &PostgresStore) -> i64 {
    let session = store.session().await.unwrap();
    session.query_one(HEARTBEAT_ROWS, &[]).await.unwrap().get(0)
}

#[tokio::test]
async fn production_jobs_schedule_litellms_list() {
    let fixture = provision().await;
    let mut env = startup_database_environment(&fixture);
    jobs_environment(&mut env);
    let startup = Arc::new(detached_startup());
    let mut inputs = lifespan_inputs(base_config(), env, Arc::clone(&startup));
    let started = startup_lifespan::start(&mut inputs).await.unwrap().started;
    let scheduler = started.stop.scheduler.as_ref().unwrap();
    let scheduled = [
        PROXY_WORKER_HEARTBEAT_JOB_ID,
        RESET_BUDGET_JOB_ID,
        UPDATE_SPEND_JOB_ID,
        UPDATE_DAILY_TAG_SPEND_JOB_ID,
        GATEWAY_REQUESTS_JOB_NAME,
        PERIODIC_RELOAD_JOB_ID,
        RELOAD_SEARCH_TOOLS_JOB_ID,
        RELOAD_MCP_SERVERS_JOB_ID,
        SPEND_CAPTURE_CHECK_JOB_ID,
    ];
    let missing: Vec<&str> = scheduled
        .into_iter()
        .filter(|id| scheduler.get_job(id).is_none())
        .collect();
    assert_eq!(missing, Vec::<&str>::new());
    // the server owns key rotation and the UI session cleanup, so the lifespan scheduler never holds them
    let unscheduled = [
        KEY_ROTATION_JOB_ID,
        CLEANUP_JOB_NAME,
        ADD_DEPLOYMENT_JOB_ID,
        PROMETHEUS_BUDGET_JOB_ID,
    ];
    let held: Vec<&str> = unscheduled
        .into_iter()
        .filter(|id| scheduler.get_job(id).is_some())
        .collect();
    assert_eq!(held, Vec::<&str>::new());
    run_shutdown(&inputs, started).await;
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn production_jobs_keep_one_heartbeat() {
    let fixture = provision().await;
    let mut env = startup_database_environment(&fixture);
    jobs_environment(&mut env);
    let startup = Arc::new(detached_startup());
    let mut inputs = lifespan_inputs(base_config(), env.clone(), Arc::clone(&startup));
    let started = startup_lifespan::start(&mut inputs).await.unwrap().started;
    let store = Arc::clone(&started.database.as_ref().unwrap().store);
    assert_eq!(heartbeat_rows(&store).await, 1);
    run_shutdown(&inputs, started).await;
    let reopened = open_seeded_database(&env).await;
    assert_eq!(heartbeat_rows(&reopened.handle.store).await, 0);
    close_database(reopened).await;
    yield_now().await;
    fixture.close_async().await.unwrap();
}
