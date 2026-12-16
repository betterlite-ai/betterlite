use std::sync::Arc;

use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_config::types::Config;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::ExposeSecret as _;
use tokio::task::yield_now;

use super::support::{
    batch_execute, capture_logs, close_opened, config_with_litellm, detached_startup,
    environment_map, execute_sql, load_config, open_fixture, provision, query_value, refused_port,
    reporter, secret_lookup, set_general_settings,
};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::{Env, ShutdownSteps as _, StartupSteps as _};
use crate::lifespan::production::{ProductionShutdown, ProductionStartup};
use crate::startup_checks::database_steps::OpenDatabase;

const SQL_INSERT_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "password", "updated_at") VALUES ($1, $2, TIMESTAMP '2000-01-01 00:00:00')"#;
const SQL_SELECT_USER_PASSWORD: &str =
    r#"SELECT "password" FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#;
const SQL_INSERT_PERMISSION: &str =
    r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, agents) VALUES ($1, $2)"#;
const SQL_SELECT_PERMISSION_AGENTS: &str =
    r#"SELECT agents FROM "LiteLLM_ObjectPermissionTable" WHERE object_permission_id = $1"#;
const SQL_INSERT_UI_SETTINGS: &str = r#"INSERT INTO "LiteLLM_UISettings" (id, ui_settings, updated_at) VALUES ('ui_settings', $1::text::jsonb, now())"#;
const SQL_INVALIDATE_UI_SETTINGS: &str =
    r#"UPDATE "LiteLLM_UISettings" SET ui_settings = '[]'::jsonb WHERE id = 'ui_settings'"#;
const SQL_DROP_CONFIG: &str = r#"DROP TABLE "LiteLLM_Config""#;
const SQL_DROP_GATEWAY: &str = r#"DROP TABLE "LiteLLM_DailyGatewayRequests""#;
const SQL_SELECT_GATEWAY_COUNTS: &str = r#"SELECT successful_requests, failed_requests FROM "LiteLLM_DailyGatewayRequests" WHERE category = 'completion' AND route = '/v1/chat/completions'"#;
const ALPHA_ENTRY: &str = r#"{"agent_name":"alpha","agent_card_params":{"model":"gpt-4o"}}"#;
const ALPHA_STABLE: &str = "8ed3f6ad685b959ead7022518e1af76cd816f8e8ec7ccdda1ed4018e8f2223f8";
const ALPHA_LEGACY: &str = "00afdb1e315efd7d8d96382f3925c7d46dee40711cffe80449b0dcb21f731322";

async fn seed_user(store: &PostgresStore, user: &str, password: Option<&str>) {
    execute_sql(store, SQL_INSERT_USER, &[&user, &password]).await;
}

async fn open_with_flag() -> (PostgresFixture, OpenDatabase) {
    let fixture = provision().await;
    let env = environment_map(&[
        ("DATABASE_URL", fixture.options.url.expose_secret()),
        ("DISABLE_PRISMA_HEALTH_CHECK_ON_STARTUP", "true"),
    ]);
    let config = load_config("", &[]);
    let startup = detached_startup();
    let lookup = secret_lookup();
    let opened = startup
        .database_setup(&config, &env, &lookup, reporter())
        .await
        .unwrap()
        .expect("the database opens");
    (fixture, opened)
}

fn redis_config() -> Config {
    load_config(
        "litellm_settings:\n  default_redis_ttl: 120\n",
        &[("DEFAULT_REDIS_MAJOR_VERSION", "6")],
    )
}

#[tokio::test]
async fn a_database_step_returns_a_handle_whose_store_reads_a_row() {
    let (fixture, opened) = open_fixture().await;
    seed_user(&opened.handle.store, "alice", Some("stored-hash")).await;
    let stored: String = query_value(&opened.handle.store, SQL_SELECT_USER_PASSWORD, "alice").await;
    assert_eq!(stored, "stored-hash");
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn the_stop_steps_close_the_pool_once() {
    let (fixture, opened) = open_with_flag().await;
    let OpenDatabase {
        mut running,
        handle,
        lifecycle,
        ..
    } = opened;
    let shutdown = ProductionShutdown;
    shutdown.stop_health_watchdog(&lifecycle).await.unwrap();
    shutdown.stop_token_refresh(&mut running).await.unwrap();
    shutdown.stop_token_refresh(&mut running).await.unwrap();
    shutdown.deregister_heartbeat(&mut running).await.unwrap();
    shutdown.deregister_heartbeat(&mut running).await.unwrap();
    shutdown.disconnect_database(&mut running).await.unwrap();
    shutdown.disconnect_database(&mut running).await.unwrap();
    assert!(running.pool.is_none());
    assert!(running.startup.is_none());
    assert!(running.heartbeat.is_none());
    assert!(running.refresh.is_none());
    let refused = handle.store.session().await.unwrap_err();
    assert!(refused.to_string().contains("No DB Connected"));
    drop(handle);
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn migrations_run_against_an_open_database() {
    let (fixture, opened) = open_fixture().await;
    let config = load_config(
        "general_settings:\n  master_key: sk-current\n",
        &[
            ("LITELLM_MIGRATE_FROM_MASTER_KEY", "sk-previous"),
            ("LITELLM_SALT_KEY", "salt"),
        ],
    );
    detached_startup()
        .migrations(&opened.handle, &config)
        .await
        .unwrap();
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn password_migration_reports_and_rewrites_plaintext() {
    let (fixture, opened) = open_fixture().await;
    let startup = detached_startup();
    seed_user(&opened.handle.store, "alice", Some("hunter2")).await;
    let report = startup.password_migration(&opened.handle).await.unwrap();
    assert_eq!(report, "Migrated 1 plaintext passwords to scrypt");
    let stored: String = query_value(&opened.handle.store, SQL_SELECT_USER_PASSWORD, "alice").await;
    assert!(stored.starts_with("scrypt:"));
    let second = startup.password_migration(&opened.handle).await.unwrap();
    assert_eq!(second, "No plaintext passwords found");
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn agent_grant_migration_rewrites_legacy_ids() {
    let (fixture, opened) = open_fixture().await;
    let legacy = vec![ALPHA_LEGACY.to_owned()];
    execute_sql(
        &opened.handle.store,
        SQL_INSERT_PERMISSION,
        &[&"p1", &legacy],
    )
    .await;
    let entry: Json = serde_json::from_str(ALPHA_ENTRY).unwrap();
    let registry = AgentRegistry::default();
    registry.load_agents_from_config(Some(&[entry])).unwrap();
    let migration = detached_startup()
        .agent_grant_migration(&opened.handle, Arc::new(registry))
        .await
        .unwrap();
    assert_eq!(migration.rewritten, 1);
    assert_eq!(migration.missed, 0);
    let agents: Vec<String> =
        query_value(&opened.handle.store, SQL_SELECT_PERMISSION_AGENTS, "p1").await;
    assert_eq!(agents, vec![ALPHA_STABLE.to_owned()]);
    close_opened(opened, fixture).await;
}

async fn select_usage_redis_ignores_bad_documents(
    startup: &ProductionStartup,
    handle: &DatabaseHandle,
    config: &Config,
    env: &Env,
    lookup: &SecretLookup,
) {
    let empty = startup
        .select_usage_redis(Some(handle), config, env, lookup)
        .await
        .unwrap();
    assert!(empty.is_none());
    set_general_settings(&handle.store, r#"{"coordination_redis":{"port":6380}}"#).await;
    let (logs, guard) = capture_logs();
    let targetless = startup
        .select_usage_redis(Some(handle), config, env, lookup)
        .await
        .unwrap();
    drop(guard);
    assert!(targetless.is_none());
    assert!(
        logs.contents()
            .contains("names no connection target; ignoring it.")
    );
    let mut malformed = redis_config();
    config_with_litellm(
        &mut malformed,
        ConfigObject::from([(
            "enable_redis_auth_cache".to_owned(),
            ConfigValue::Text("yes".to_owned()),
        )]),
    );
    let error = startup
        .select_usage_redis(Some(handle), &malformed, env, lookup)
        .await
        .err()
        .expect("the malformed document is rejected");
    assert_eq!(error.step, "select_usage_redis");
}

async fn select_usage_redis_ignores_unreadable_config(
    startup: &ProductionStartup,
    handle: &DatabaseHandle,
    config: &Config,
    env: &Env,
    lookup: &SecretLookup,
) {
    batch_execute(&handle.store, SQL_DROP_CONFIG).await;
    let (logs, guard) = capture_logs();
    let unreadable = startup
        .select_usage_redis(Some(handle), config, env, lookup)
        .await
        .unwrap();
    drop(guard);
    assert!(unreadable.is_none());
    assert!(
        logs.contents()
            .contains("Could not read coordination_redis from the database:")
    );
}

#[tokio::test]
async fn select_usage_redis_uses_a_persisted_target() {
    let (fixture, opened) = open_fixture().await;
    let startup = detached_startup();
    let config = redis_config();
    let env = environment_map(&[]);
    let lookup = secret_lookup();
    let handle = &opened.handle;
    select_usage_redis_ignores_bad_documents(&startup, handle, &config, &env, &lookup).await;
    let refused = refused_port();
    let port = refused.address.port();
    let row = format!(r#"{{"coordination_redis":{{"host":"127.0.0.1","port":{port}}}}}"#);
    set_general_settings(&handle.store, &row).await;
    let selected = startup
        .select_usage_redis(Some(handle), &config, &env, &lookup)
        .await
        .unwrap()
        .expect("the saved target builds a cache");
    assert_eq!(selected.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(
        selected.transport.settings.host.as_deref(),
        Some("127.0.0.1")
    );
    assert_eq!(selected.transport.settings.port, Some(i64::from(port)));
    assert_eq!(selected.default_ttl, 120);
    assert_eq!(selected.redis_major_version, 6);
    select_usage_redis_ignores_unreadable_config(&startup, handle, &config, &env, &lookup).await;
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn ui_settings_syncs_a_stored_row() {
    let (fixture, opened) = open_fixture().await;
    let startup = detached_startup();
    let handle = &opened.handle;
    let empty = load_config("", &[]);
    let (empty_logs, empty_guard) = capture_logs();
    startup.ui_settings(handle, &empty).await.unwrap();
    drop(empty_guard);
    assert!(!empty_logs.contents().contains("Synced UI settings"));
    let payload = r#"{"forward_client_headers_to_llm_api": true}"#;
    execute_sql(&handle.store, SQL_INSERT_UI_SETTINGS, &[&payload]).await;
    let (synced_logs, synced_guard) = capture_logs();
    startup.ui_settings(handle, &empty).await.unwrap();
    drop(synced_guard);
    assert!(synced_logs.contents().contains(
        "Synced UI settings to general_settings on startup: ['forward_client_headers_to_llm_api']"
    ));
    execute_sql(&handle.store, SQL_INVALIDATE_UI_SETTINGS, &[]).await;
    let (refresh_logs, refresh_guard) = capture_logs();
    startup.ui_settings(handle, &empty).await.unwrap();
    drop(refresh_guard);
    assert!(
        refresh_logs
            .contents()
            .contains("Could not refresh UI settings from the database")
    );
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn gateway_flush_commits_counts_and_restores_on_failure() {
    let (fixture, opened) = open_fixture().await;
    let handle = &opened.handle;
    let shutdown = ProductionShutdown;
    let acc = GatewayRequestAccumulator::default();
    shutdown.flush_gateway_requests(handle, &acc).await.unwrap();
    acc.record("completion", "/v1/chat/completions", 200);
    acc.record("completion", "/v1/chat/completions", 201);
    acc.record("completion", "/v1/chat/completions", 500);
    shutdown.flush_gateway_requests(handle, &acc).await.unwrap();
    assert!(acc.counts.lock().unwrap().is_empty());
    let session = handle.store.session().await.unwrap();
    let row = session
        .query_one(SQL_SELECT_GATEWAY_COUNTS, &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 2);
    assert_eq!(row.get::<_, i64>(1), 1);
    drop(session);
    batch_execute(&handle.store, SQL_DROP_GATEWAY).await;
    acc.record("completion", "/v1/chat/completions", 200);
    let (logs, guard) = capture_logs();
    shutdown.flush_gateway_requests(handle, &acc).await.unwrap();
    drop(guard);
    assert!(
        logs.contents()
            .contains("failed to commit 1 rows, retrying on the next flush:")
    );
    assert_eq!(acc.drain().len(), 1);
    close_opened(opened, fixture).await;
}
