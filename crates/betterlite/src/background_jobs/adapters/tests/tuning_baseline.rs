use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::RouterSettings;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::TableSettings;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::ports::{
    OidcHttp, OidcHttpError, OidcRequest, OidcResponse,
};
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server_inference::router_preview_validation::catalog::AutoRouterCatalog as _;
use betterlite_server_management::db_row_decrypt::error::DbRowDecryptError;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use clap::Parser;
use deadpool_postgres::{Client as PooledClient, Manager, Pool};
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::yield_now;
use tokio::time::timeout;
use tokio_postgres::NoTls;

use super::super::tuning_baseline::{
    PostgresTuningBaselineStore, TuningBaseline, TuningBaselineParts,
};
use super::super::worker::OffRuntimeError;
use super::support::{cipher, database_handle, json_value, overlay_with_general, workers};
use crate::background_jobs::adapters::tests::deployment_support::SyncHarness;
use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::ports::TuningGate;
use crate::config_boot::test_support::{capture_logs, secret_lookup};
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::database::DatabaseModelRows;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::error::StartupCheckError;
use crate::startup_checks::tuning::tuning_limit_violation;
use crate::startup_checks::tuning_baseline::{
    AUTO_ROUTER_LICENSE_REMEDY, BaselineWriteError, TUNING_BASELINE_PARAM_NAME,
    TuningBaselineStore as _,
};

const EMPTY_FINGERPRINT: &str = "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
const KEYWORDS_A_FINGERPRINT: &str =
    "288bc4eb844e342af70ed64a73035eb69f5500753e8d09c3013d59ce6f6b123d";

const SCHEMA_SQL: &str = r#"
CREATE TABLE "LiteLLM_ProxyModelTable" (
    model_id TEXT PRIMARY KEY,
    model_name TEXT NOT NULL,
    litellm_params JSONB NOT NULL,
    model_info JSONB
);
CREATE TABLE "LiteLLM_Config" (
    param_name TEXT PRIMARY KEY,
    param_value JSONB
);
"#;

const INSERT_MODEL_SQL: &str = "INSERT INTO \"LiteLLM_ProxyModelTable\" \
    (model_id, model_name, litellm_params, model_info) \
    VALUES ($1, $2, $3::text::jsonb, $4::text::jsonb)";

const INSERT_BASELINE_SQL: &str = "INSERT INTO \"LiteLLM_Config\" \
    (\"param_name\", \"param_value\") VALUES ($1, to_jsonb($2::text))";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["tuning-baseline-adapter"])
        .url
        .map(SecretString::from)
}

struct Database {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Database {
    async fn new() -> Self {
        let fixture = PostgresFixture::provision_with_statements(
            test_url().as_ref(),
            vec![SCHEMA_SQL.to_owned()],
        )
        .resolve()
        .await
        .unwrap();
        let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(2).build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    async fn seed_row(&self, id: &str, model_name: &str, params: &str, model_info: &str) {
        let client = self.store.session().await.unwrap();
        client
            .execute(INSERT_MODEL_SQL, &[&id, &model_name, &params, &model_info])
            .await
            .unwrap();
    }

    async fn seed_router(&self, id: &str, model_name: &str, keywords: &str) {
        let params = format!(
            r#"{{"model":"auto_router/complexity_router/{model_name}","complexity_router_config":{{"code_keywords":{keywords}}}}}"#
        );
        self.seed_row(id, model_name, &params, "{}").await;
    }

    async fn seed_baseline_row(&self, value: &str) {
        let client = self.store.session().await.unwrap();
        client
            .execute(INSERT_BASELINE_SQL, &[&TUNING_BASELINE_PARAM_NAME, &value])
            .await
            .unwrap();
    }

    fn baseline_store(&self) -> PostgresTuningBaselineStore {
        PostgresTuningBaselineStore {
            store: Arc::clone(&self.store),
            settings: TableSettings::default(),
        }
    }

    async fn warm_pool(&self) {
        let first = self.store.session().await.unwrap();
        let second = self.store.session().await.unwrap();
        drop(first);
        drop(second);
    }

    async fn lock_config(&self) -> PooledClient {
        let held = self.store.session().await.unwrap();
        held.batch_execute("BEGIN; LOCK TABLE \"LiteLLM_Config\" IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        held
    }

    async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

fn catalog_spec(id: &str, model_name: &str, keywords: &str, db_model: bool) -> DeploymentSpec {
    let params: JsonObject = serde_json::from_str(&format!(
        r#"{{"model":"auto_router/complexity_router/{model_name}","complexity_router_config":{{"code_keywords":{keywords}}}}}"#
    ))
    .expect("router litellm params");
    let info: JsonObject =
        serde_json::from_str(&format!(r#"{{"id":"{id}","db_model":{db_model}}}"#))
            .expect("router model info");
    DeploymentSpec::new(
        model_name.to_owned(),
        params,
        info,
        JsonObject::new(),
        String::new,
    )
    .expect("a router deployment spec")
}

pub(super) fn router_handle(specs: Vec<DeploymentSpec>) -> Arc<RouterHandle> {
    let router = ProxyRouter::build(RouterParts {
        entries: Vec::new(),
        generated_ids: Vec::new(),
        settings: RouterSettings::default(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: Vec::new(),
        cache_responses: false,
        environment: BTreeMap::new(),
        construction: RouterConstruction::default(),
        timezones: TimeZoneDatabase::from_env(),
    })
    .expect("an empty router builds");
    let mut catalog = DeploymentCatalog::default();
    for spec in specs {
        catalog.push(spec);
    }
    let mut held = router
        .catalog
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    *held = Arc::new(catalog);
    drop(held);
    Arc::new(RouterHandle::new(Some(router)))
}

fn gate(database: &Database, router: Vec<DeploymentSpec>) -> TuningBaseline {
    gate_with(database, router, None, secret_lookup(None))
}

fn gate_with(
    database: &Database,
    router: Vec<DeploymentSpec>,
    model_list: Option<&JsonValue>,
    secrets: SecretLookup,
) -> TuningBaseline {
    let deployment_sync = SyncHarness::with_rows(Arc::new(DatabaseModelRows)).sync;
    gate_with_sync(
        database,
        router_handle(router),
        model_list,
        secrets,
        deployment_sync,
    )
}

fn gate_with_sync(
    database: &Database,
    router: Arc<RouterHandle>,
    model_list: Option<&JsonValue>,
    secrets: SecretLookup,
    deployment_sync: Arc<DeploymentSync>,
) -> TuningBaseline {
    let overlay = overlay_with_general(&json_value("{}"));
    if let Some(entries) = model_list {
        let mut snapshot = BTreeMap::new();
        let _previous = snapshot.insert(String::from("model_list"), entries.clone());
        let mut config = overlay.config.try_lock().unwrap();
        config.replace_snapshot(&snapshot);
        drop(config);
    }
    let handle = DatabaseHandle {
        store: Arc::clone(&database.store),
        reader: Arc::clone(&database.store),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    TuningBaseline::new(TuningBaselineParts {
        database: handle,
        deployment_sync,
        overlay: Arc::new(AsyncMutex::new(overlay)),
        router,
        workers: workers(),
        cipher: Arc::new(cipher()),
        warnings: Arc::new(Warnings::default()),
        secrets,
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
    })
}

#[tokio::test]
async fn tuning_gate_refuses_a_database_with_more_changed_routers_than_the_limit() {
    let database = Database::new().await;
    database
        .seed_baseline_row(&format!(
            r#"{{"db:model-a": "{EMPTY_FINGERPRINT}", "db:model-b": "{EMPTY_FINGERPRINT}"}}"#
        ))
        .await;
    database
        .seed_router("model-a", "router-a", r#"["a"]"#)
        .await;
    database
        .seed_router("model-b", "router-b", r#"["b"]"#)
        .await;
    let tuning = gate(&database, Vec::new());
    let error = TuningGate::enforce(&tuning).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "model_list: {} {AUTO_ROUTER_LICENSE_REMEDY}",
            tuning_limit_violation(2, Some(1)).unwrap()
        )
    );
    assert!(matches!(
        BackgroundJobError::from(error),
        BackgroundJobError::Tuning(_)
    ));
    database.close().await;
}

#[tokio::test]
async fn a_single_changed_router_is_within_the_open_source_limit() {
    let database = Database::new().await;
    database
        .seed_baseline_row(&format!(r#"{{"db:model-a": "{KEYWORDS_A_FINGERPRINT}"}}"#))
        .await;
    database
        .seed_router("model-a", "router-a", r#"["b"]"#)
        .await;
    let tuning = gate(&database, Vec::new());
    TuningGate::enforce(&tuning).await.unwrap();
    database.close().await;
}

#[tokio::test]
async fn configured_model_list_routers_count_toward_the_limit() {
    let database = Database::new().await;
    database
        .seed_baseline_row(&format!(
            r#"{{"yaml:[\"config-router\",[]]": "{EMPTY_FINGERPRINT}", "db:model-a": "{EMPTY_FINGERPRINT}"}}"#
        ))
        .await;
    database
        .seed_router("model-a", "router-a", r#"["a"]"#)
        .await;
    let tuning = gate(
        &database,
        vec![catalog_spec(
            "config-id",
            "config-router",
            r#"["c"]"#,
            false,
        )],
    );
    let error = TuningGate::enforce(&tuning).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "model_list: {} {AUTO_ROUTER_LICENSE_REMEDY}",
            tuning_limit_violation(2, Some(1)).unwrap()
        )
    );
    database.close().await;
}

#[tokio::test]
async fn a_database_deployment_replacing_a_configured_one_counts_once() {
    let database = Database::new().await;
    database
        .seed_baseline_row(&format!(
            r#"{{"yaml:[\"config-router\",[]]": "{EMPTY_FINGERPRINT}", "db:shared-id": "{EMPTY_FINGERPRINT}"}}"#
        ))
        .await;
    database
        .seed_router("shared-id", "router-shared", r#"["b"]"#)
        .await;
    let stale_model_list = json_value(
        r#"[{"model_name":"config-router","model_info":{"id":"shared-id"},"litellm_params":{"model":"auto_router/complexity_router/config-router","complexity_router_config":{"code_keywords":["a"]}}}]"#,
    );
    let tuning = gate_with(
        &database,
        vec![catalog_spec("shared-id", "router-shared", r#"["b"]"#, true)],
        Some(&stale_model_list),
        secret_lookup(None),
    );
    TuningGate::enforce(&tuning).await.unwrap();
    database.close().await;
}

#[tokio::test]
async fn the_first_boot_records_the_database_routers_baseline() {
    let (logs, _guard) = capture_logs();
    let database = Database::new().await;
    database
        .seed_router("model-a", "router-a", r#"["a"]"#)
        .await;
    let tuning = gate(&database, Vec::new());
    TuningGate::enforce(&tuning).await.unwrap();
    let stored: String = {
        let client = database.store.session().await.unwrap();
        let row = client
            .query_one(
                "SELECT \"param_value\" #>> '{}' FROM \"LiteLLM_Config\" WHERE \"param_name\" = $1",
                &[&TUNING_BASELINE_PARAM_NAME],
            )
            .await
            .unwrap();
        row.get(0)
    };
    assert_eq!(
        stored,
        format!(r#"{{"db:model-a": "{KEYWORDS_A_FINGERPRINT}"}}"#)
    );
    assert!(
        logs.contents()
            .contains("Recorded heuristic-v1 tuning baseline for 1 auto-router(s)")
    );
    database.close().await;
}

#[tokio::test]
async fn the_postgres_store_records_and_reads_the_baseline() {
    let database = Database::new().await;
    let store = database.baseline_store();
    assert_eq!(
        store
            .find_baseline(TUNING_BASELINE_PARAM_NAME)
            .await
            .unwrap(),
        None
    );
    let snapshot = r#"{"yaml:router": "abc"}"#;
    store
        .record_baseline(TUNING_BASELINE_PARAM_NAME, snapshot)
        .await
        .unwrap();
    assert_eq!(
        store
            .find_baseline(TUNING_BASELINE_PARAM_NAME)
            .await
            .unwrap(),
        Some(Json::Text(String::from(snapshot)))
    );
    assert!(matches!(
        store
            .record_baseline(TUNING_BASELINE_PARAM_NAME, snapshot)
            .await,
        Err(BaselineWriteError::UniqueViolation)
    ));
    database.close().await;
}

#[tokio::test]
async fn the_postgres_store_reads_null_and_object_rows() {
    let database = Database::new().await;
    let store = database.baseline_store();
    {
        let client = database.store.session().await.unwrap();
        client
            .execute(
                "INSERT INTO \"LiteLLM_Config\" (\"param_name\", \"param_value\") VALUES ($1, NULL)",
                &[&"null_param"],
            )
            .await
            .unwrap();
        client
            .batch_execute(
                "INSERT INTO \"LiteLLM_Config\" (\"param_name\", \"param_value\") VALUES ('object_param', '{\"a\":\"b\"}'::jsonb)",
            )
            .await
            .unwrap();
    };
    assert_eq!(
        store.find_baseline("null_param").await.unwrap(),
        Some(Json::Null)
    );
    assert!(matches!(
        store.find_baseline("object_param").await.unwrap(),
        Some(Json::Object(_))
    ));
    database.close().await;
}

#[tokio::test]
async fn the_postgres_store_surfaces_database_errors() {
    let database = Database::new().await;
    let store = database.baseline_store();
    {
        let client = database.store.session().await.unwrap();
        client
            .batch_execute("DROP TABLE \"LiteLLM_Config\"")
            .await
            .unwrap();
    };
    let find_error = store
        .find_baseline(TUNING_BASELINE_PARAM_NAME)
        .await
        .unwrap_err();
    assert!(!find_error.to_string().is_empty());
    assert!(matches!(
        store
            .record_baseline(TUNING_BASELINE_PARAM_NAME, "{}")
            .await,
        Err(BaselineWriteError::Database(_))
    ));
    database.close().await;
}

#[tokio::test]
async fn the_postgres_store_times_out_waiting_for_a_pooled_connection() {
    let database = Database::new().await;
    let mut store = database.baseline_store();
    store.settings.acquire_timeout = Duration::from_millis(100);
    let first = database.store.session().await.unwrap();
    let second = database.store.session().await.unwrap();
    let error = store
        .find_baseline(TUNING_BASELINE_PARAM_NAME)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("did not finish within 100ms"));
    drop(first);
    drop(second);
    database.close().await;
}

#[tokio::test]
async fn the_postgres_store_times_out_a_locked_baseline_read() {
    let database = Database::new().await;
    database.warm_pool().await;
    let held = database.lock_config().await;
    let mut store = database.baseline_store();
    store.settings.query_timeout = Duration::from_millis(200);
    let error = store
        .find_baseline(TUNING_BASELINE_PARAM_NAME)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("did not finish within 200ms"));
    held.batch_execute("ROLLBACK").await.unwrap();
    drop(held);
    database.close().await;
}

#[tokio::test]
async fn the_postgres_store_times_out_a_locked_baseline_insert() {
    let database = Database::new().await;
    database.warm_pool().await;
    let held = database.lock_config().await;
    let mut store = database.baseline_store();
    store.settings.query_timeout = Duration::from_millis(200);
    let error = store
        .record_baseline(TUNING_BASELINE_PARAM_NAME, "{}")
        .await
        .unwrap_err();
    assert!(matches!(&error, BaselineWriteError::Database(_)));
    assert!(error.to_string().contains("did not finish within 200ms"));
    held.batch_execute("ROLLBACK").await.unwrap();
    drop(held);
    database.close().await;
}

struct OidcProbe {
    requests: AtomicUsize,
    inside_runtime: AtomicBool,
}

impl OidcHttp for OidcProbe {
    fn get(&self, _request: OidcRequest) -> Result<OidcResponse, OidcHttpError> {
        self.inside_runtime
            .store(Handle::try_current().is_ok(), Ordering::SeqCst);
        let _previous = self.requests.fetch_add(1, Ordering::SeqCst);
        Ok(OidcResponse {
            status: 200,
            body: b"google-token".to_vec(),
        })
    }
}

#[tokio::test]
async fn model_rows_decrypt_outside_the_runtime_and_keep_the_oidc_cache() {
    let database = Database::new().await;
    database
        .seed_row(
            "model-a",
            "gpt-4o",
            r#"{"model":"openai/gpt-4o","api_key":"os.environ/oidc/google/test-audience"}"#,
            "{}",
        )
        .await;
    let probe = Arc::new(OidcProbe {
        requests: AtomicUsize::new(0),
        inside_runtime: AtomicBool::new(true),
    });
    let mut lookup = secret_lookup(None);
    lookup.oidc_http = Arc::<OidcProbe>::clone(&probe);
    let tuning = gate_with(&database, Vec::new(), None, lookup);
    TuningGate::enforce(&tuning).await.unwrap();
    TuningGate::enforce(&tuning).await.unwrap();
    assert!(!probe.inside_runtime.load(Ordering::SeqCst));
    assert_eq!(probe.requests.load(Ordering::SeqCst), 1);
    database.close().await;
}

#[tokio::test]
async fn secret_resolution_failure_fails_the_tuning_gate() {
    let database = Database::new().await;
    database
        .seed_row(
            "model-a",
            "gpt-4o",
            r#"{"model":"openai/gpt-4o","api_key":"os.environ/oidc/google/test-audience"}"#,
            "{}",
        )
        .await;
    let tuning = gate(&database, Vec::new());
    let error = TuningGate::enforce(&tuning).await.unwrap_err();
    assert!(matches!(
        error,
        StartupCheckError::TuningBaselineDecrypt(DbRowDecryptError::SecretLookup(_))
    ));
    database.close().await;
}

#[tokio::test]
async fn tuning_read_rebuilds_catalog_when_model_loading_is_disabled() {
    let database = Database::new().await;
    database
        .seed_router("model-a", "router-a", r#"["a"]"#)
        .await;
    let overlay = overlay_with_general(&json_value(r#"{"supported_db_objects":["teams"]}"#));
    let deployment_sync =
        SyncHarness::with_rows_and_overlay(Arc::new(DatabaseModelRows), overlay).sync;
    let tuning = gate_with_sync(
        &database,
        router_handle(Vec::new()),
        None,
        secret_lookup(None),
        Arc::clone(&deployment_sync),
    );
    TuningGate::enforce(&tuning).await.unwrap();
    let catalog = deployment_sync
        .catalog()
        .expect("the model read builds the catalog");
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].model_id, "model-a");
    database.close().await;
}

#[tokio::test]
async fn a_missing_database_skips_the_gate_and_logs() {
    let (logs, _guard) = capture_logs();
    let deployment_sync = SyncHarness::with_rows(Arc::new(DatabaseModelRows)).sync;
    let tuning = TuningBaseline::new(TuningBaselineParts {
        database: database_handle(),
        deployment_sync,
        overlay: Arc::new(AsyncMutex::new(overlay_with_general(&json_value("{}")))),
        router: router_handle(Vec::new()),
        workers: workers(),
        cipher: Arc::new(cipher()),
        warnings: Arc::new(Warnings::default()),
        secrets: secret_lookup(None),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
    });
    TuningGate::enforce(&tuning).await.unwrap();
    assert!(
        logs.contents()
            .contains("Error getting new models from DB - no database client")
    );
    assert!(
        logs.contents()
            .contains("Heuristic-v1 tuning baseline unavailable, gate not enforced this boot")
    );
}

#[tokio::test]
async fn a_locked_model_table_skips_the_gate_before_startup_stalls() {
    let (logs, _guard) = capture_logs();
    let database = Database::new().await;
    database.warm_pool().await;
    let held = database.store.session().await.unwrap();
    held.batch_execute("BEGIN; LOCK TABLE \"LiteLLM_ProxyModelTable\" IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let mut tuning = gate(&database, Vec::new());
    tuning.settings.query_timeout = Duration::from_millis(200);
    timeout(Duration::from_secs(5), tuning.enforce())
        .await
        .unwrap()
        .unwrap();
    assert!(
        logs.contents()
            .contains("timed out reading tuning model rows")
    );
    assert!(logs.contents().contains("gate not enforced this boot"));
    // The other slot still holds the lock, so the pool must replace the busy connection.
    assert_eq!(database.store.pool.as_ref().unwrap().status().size, 1);
    timeout(Duration::from_secs(5), async {
        let fresh = database.store.session().await.unwrap();
        fresh.query_one("SELECT 1", &[]).await.unwrap();
    })
    .await
    .unwrap();
    held.batch_execute("ROLLBACK").await.unwrap();
    drop(held);
    database.close().await;
}

#[tokio::test]
async fn server_cancelled_model_reads_discard_the_connection() {
    let (logs, _guard) = capture_logs();
    let database = Database::new().await;
    let client = database.store.session().await.unwrap();
    // Force QUERY_CANCELED without racing the client timer.
    client
        .batch_execute(
            r#"
            DROP TABLE "LiteLLM_ProxyModelTable";
            CREATE FUNCTION cancel_read() RETURNS text LANGUAGE plpgsql AS $$
            BEGIN
                RAISE EXCEPTION 'cancelled model read' USING ERRCODE = '57014';
            END;
            $$;
            CREATE VIEW "LiteLLM_ProxyModelTable" AS SELECT cancel_read() AS model_id;
            "#,
        )
        .await
        .unwrap();
    drop(client);
    gate(&database, Vec::new()).enforce().await.unwrap();
    assert!(
        logs.contents()
            .contains("timed out reading tuning model rows")
    );
    assert_eq!(database.store.pool.as_ref().unwrap().status().size, 0);
    database.close().await;
}

#[tokio::test]
async fn a_missing_model_table_is_a_failed_read_not_a_timeout() {
    let (logs, _guard) = capture_logs();
    let database = Database::new().await;
    let client = database.store.session().await.unwrap();
    client
        .batch_execute("DROP TABLE \"LiteLLM_ProxyModelTable\"")
        .await
        .unwrap();
    drop(client);
    gate(&database, Vec::new()).enforce().await.unwrap();
    let output = logs.contents();
    assert!(output.contains("Error getting new models from DB"));
    assert!(output.contains("gate not enforced this boot"));
    assert!(!output.contains("timed out reading tuning model rows"));
    database.close().await;
}

#[tokio::test]
async fn a_replacement_during_the_model_read_counts_once() {
    let database = Database::new().await;
    database.seed_baseline_row(&format!(
        r#"{{"yaml:[\"config-router\",[]]": "{EMPTY_FINGERPRINT}", "db:shared-id": "{EMPTY_FINGERPRINT}"}}"#
    )).await;
    database
        .seed_router("shared-id", "router-shared", r#"["b"]"#)
        .await;
    let handle = router_handle(vec![catalog_spec(
        "shared-id",
        "config-router",
        r#"["a"]"#,
        false,
    )]);
    let router = handle.get().unwrap();
    let sync = SyncHarness::with_rows(Arc::new(DatabaseModelRows)).sync;
    let tuning = gate_with_sync(&database, handle, None, secret_lookup(None), sync);
    let first = database.store.session().await.unwrap();
    let second = database.store.session().await.unwrap();
    let mut enforcing = Box::pin(tuning.enforce());
    assert!(enforcing.as_mut().now_or_never().is_none());
    let mut replacement = DeploymentCatalog::default();
    replacement.push(catalog_spec("shared-id", "router-shared", r#"["b"]"#, true));
    *router.catalog.write().unwrap() = Arc::new(replacement);
    drop(first);
    drop(second);
    enforcing.await.unwrap();
    database.close().await;
}

#[tokio::test]
async fn a_closed_worker_pool_surfaces_a_typed_tuning_error() {
    let database = Database::new().await;
    let pool = workers();
    pool.slots.close();
    let tuning = TuningBaseline::new(TuningBaselineParts {
        database: DatabaseHandle {
            store: Arc::clone(&database.store),
            reader: Arc::clone(&database.store),
            availability: Arc::new(Availability::default()),
            reconnect: None,
        },
        deployment_sync: SyncHarness::with_rows(Arc::new(DatabaseModelRows)).sync,
        overlay: Arc::new(AsyncMutex::new(overlay_with_general(&json_value("{}")))),
        router: router_handle(Vec::new()),
        workers: pool,
        cipher: Arc::new(cipher()),
        warnings: Arc::new(Warnings::default()),
        secrets: secret_lookup(None),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
    });
    let error = tuning.enforce().await.unwrap_err();
    assert!(matches!(
        error,
        StartupCheckError::TuningBaselineWorker(OffRuntimeError::Unavailable)
    ));
    database.close().await;
}
