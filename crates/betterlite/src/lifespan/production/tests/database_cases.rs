use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationRedisSettings;
use secrecy::ExposeSecret as _;
use tokio::task::yield_now;
use tokio::time::timeout;

use super::super::config_json;
use super::doubles::{recording_targets, test_shutdown};
use super::support::{
    batch_execute, capture_logs, close_opened, config_with_litellm, detached_startup,
    environment_map, execute_sql, gateway_cache, load_config, open_fixture, provision, query_value,
    redis_factory, refused_port, secret_lookup, set_general_settings, setup_inputs,
};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::lifespan::ports::{
    Env, ShutdownSteps as _, StartupSteps as _, StepResult, UsageRedisInputs,
};
use crate::lifespan::production::ProductionStartup;
use crate::startup_checks::database_steps::OpenDatabase;

const SQL_INSERT_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "password", "updated_at") VALUES ($1, $2, TIMESTAMP '2000-01-01 00:00:00')"#;
const SQL_INSERT_PROXY_SPEND: &str =
    r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 12.5)"#;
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
        .database_setup(setup_inputs(&config, &env, &lookup))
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
    let shutdown = test_shutdown();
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
    let refused = handle
        .store
        .session()
        .await
        .expect_err("the closed pool refuses sessions");
    assert!(matches!(refused, DbError::Pool { .. }));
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

async fn select_from_database(
    startup: &ProductionStartup,
    handle: &DatabaseHandle,
    config: &Config,
    env: &Env,
    lookup: &SecretLookup,
) -> StepResult<Option<Arc<RedisCache>>> {
    startup
        .select_usage_redis(UsageRedisInputs {
            db: Some(handle),
            config,
            env,
            lookup,
            previous: None,
            targets: None,
            factory: &redis_factory(),
        })
        .await
}

#[derive(Clone, Copy)]
struct UsageRedisCase<'run> {
    startup: &'run ProductionStartup,
    handle: &'run DatabaseHandle,
    config: &'run Config,
    env: &'run Env,
    lookup: &'run SecretLookup,
}

async fn assert_select_none_logs(case: UsageRedisCase<'_>, expected: &str) {
    let (logs, guard) = capture_logs();
    let selected = select_from_database(
        case.startup,
        case.handle,
        case.config,
        case.env,
        case.lookup,
    )
    .await
    .unwrap();
    drop(guard);
    assert!(selected.is_none());
    assert!(logs.contents().contains(expected));
}

async fn select_usage_redis_ignores_bad_documents(case: UsageRedisCase<'_>) {
    let empty = select_from_database(
        case.startup,
        case.handle,
        case.config,
        case.env,
        case.lookup,
    )
    .await
    .unwrap();
    assert!(empty.is_none());
    set_general_settings(
        &case.handle.store,
        r#"{"coordination_redis":{"port":6380}}"#,
    )
    .await;
    assert_select_none_logs(case, "names no connection target; ignoring it.").await;
}

async fn select_usage_redis_rejects_malformed_config(case: UsageRedisCase<'_>) {
    let mut malformed = redis_config();
    config_with_litellm(
        &mut malformed,
        ConfigObject::from([(
            "enable_redis_auth_cache".to_owned(),
            ConfigValue::Text("yes".to_owned()),
        )]),
    );
    let error = select_from_database(case.startup, case.handle, &malformed, case.env, case.lookup)
        .await
        .err()
        .expect("the malformed document is rejected");
    assert_eq!(error.step, "select_usage_redis");
    let expected = CoordinationRedisSettings::from_config(&config_json(&malformed.document.values))
        .unwrap_err()
        .to_string();
    assert!(error.to_string().contains(&expected));
}

async fn select_usage_redis_ignores_unreadable_config(case: UsageRedisCase<'_>) {
    batch_execute(&case.handle.store, SQL_DROP_CONFIG).await;
    assert_select_none_logs(case, "Could not read coordination_redis from the database:").await;
}

fn assert_persisted_usage_redis(selected: &RedisCache, port: u16) {
    assert_eq!(selected.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(
        selected.transport.settings.host.as_deref(),
        Some("127.0.0.1")
    );
    assert_eq!(selected.transport.settings.port, Some(i64::from(port)));
    assert_eq!(selected.default_ttl, 120);
    assert_eq!(selected.redis_major_version, 6);
}

async fn select_persisted_usage_redis(case: UsageRedisCase<'_>) {
    let refused = refused_port();
    let port = refused.address.port();
    let row = format!(r#"{{"coordination_redis":{{"host":"127.0.0.1","port":{port}}}}}"#);
    set_general_settings(&case.handle.store, &row).await;
    let (targets, log) = recording_targets();
    let selected = case
        .startup
        .select_usage_redis(UsageRedisInputs {
            db: Some(case.handle),
            config: case.config,
            env: case.env,
            lookup: case.lookup,
            previous: None,
            targets: Some(targets.as_ref()),
            factory: &redis_factory(),
        })
        .await
        .unwrap()
        .expect("the saved target builds a cache");
    assert_persisted_usage_redis(&selected, port);
    assert_eq!(
        log.entries(),
        vec![
            String::from("spend_counter"),
            String::from("cli_sso"),
            String::from("config"),
        ]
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
    let case = UsageRedisCase {
        startup: &startup,
        handle,
        config: &config,
        env: &env,
        lookup: &lookup,
    };
    select_usage_redis_ignores_bad_documents(case).await;
    select_usage_redis_rejects_malformed_config(case).await;
    select_persisted_usage_redis(case).await;
    select_usage_redis_ignores_unreadable_config(case).await;
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn ui_settings_syncs_a_stored_row() {
    let (fixture, opened) = open_fixture().await;
    let startup = detached_startup();
    let handle = &opened.handle;
    let setting = "forward_client_headers_to_llm_api";
    let empty = load_config("", &[]);
    let (empty_logs, empty_guard) = capture_logs();
    let plain_settings = startup.ui_settings(handle, &empty).await.unwrap();
    drop(empty_guard);
    assert!(!empty_logs.contents().contains("Synced UI settings"));
    assert!(plain_settings.get(setting).is_none());
    let payload = r#"{"forward_client_headers_to_llm_api": true}"#;
    execute_sql(&handle.store, SQL_INSERT_UI_SETTINGS, &[&payload]).await;
    let (synced_logs, synced_guard) = capture_logs();
    let synced_settings = startup.ui_settings(handle, &empty).await.unwrap();
    drop(synced_guard);
    assert!(synced_logs.contents().contains(
        "Synced UI settings to general_settings on startup: ['forward_client_headers_to_llm_api']"
    ));
    assert_eq!(synced_settings.get(setting), Some(&JsonValue::Bool(true)));
    execute_sql(&handle.store, SQL_INVALIDATE_UI_SETTINGS, &[]).await;
    let (refresh_logs, refresh_guard) = capture_logs();
    let refresh_settings = startup.ui_settings(handle, &empty).await.unwrap();
    drop(refresh_guard);
    assert!(
        refresh_logs
            .contents()
            .contains("Could not refresh UI settings from the database")
    );
    assert!(refresh_settings.get(setting).is_none());
    close_opened(opened, fixture).await;
}

async fn wait_for_cached_proxy_spend(cache: &GatewayAuthCache) -> Json {
    loop {
        if let Some(value) = cache
            .cache
            .async_get(GLOBAL_PROXY_SPEND_CACHE_KEY, true)
            .await
        {
            return value;
        }
        yield_now().await;
    }
}

#[tokio::test]
async fn warm_spend_caches_the_stored_proxy_spend() {
    let (fixture, opened) = open_fixture().await;
    execute_sql(&opened.handle.store, SQL_INSERT_PROXY_SPEND, &[]).await;
    let startup = detached_startup();
    let cache = gateway_cache();
    let config = load_config("litellm_settings:\n  max_budget: 10\n", &[]);
    startup
        .warm_spend(&opened.handle, &config, &cache)
        .await
        .unwrap();
    let cached = timeout(Duration::from_secs(10), wait_for_cached_proxy_spend(&cache))
        .await
        .expect("warming stores the proxy spend in the shared cache");
    let Json::Number(amount) = cached else {
        panic!("the cached proxy spend is a JSON number");
    };
    assert_eq!(amount.as_f64(), Some(12.5_f64));
    let tasks = startup.tasks();
    tasks.close();
    tasks.wait().await;
    close_opened(opened, fixture).await;
}

#[tokio::test]
async fn gateway_flush_commits_counts_and_restores_on_failure() {
    let (fixture, opened) = open_fixture().await;
    let handle = &opened.handle;
    let shutdown = test_shutdown();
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

#[tokio::test]
async fn gateway_flush_times_out_and_restores_counts() {
    let (fixture, opened) = open_fixture().await;
    let shutdown = test_shutdown().with_gateway_deadline(Duration::from_millis(50));
    let acc = GatewayRequestAccumulator::default();
    acc.record("completion", "/v1/chat/completions", 200);
    let mut blocker = opened.handle.store.session().await.unwrap();
    let lock = blocker.transaction().await.unwrap();
    lock.batch_execute(r#"LOCK TABLE "LiteLLM_DailyGatewayRequests" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let (logs, guard) = capture_logs();
    shutdown
        .flush_gateway_requests(&opened.handle, &acc)
        .await
        .unwrap();
    drop(guard);
    lock.rollback().await.unwrap();
    drop(blocker);
    assert!(
        logs.contents()
            .contains("the gateway request upsert timed out after")
    );
    assert_eq!(acc.drain().len(), 1);
    close_opened(opened, fixture).await;
}
