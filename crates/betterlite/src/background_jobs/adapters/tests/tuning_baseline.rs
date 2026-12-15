use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::yield_now;
use tokio_postgres::NoTls;

use super::super::tuning_baseline::{
    PostgresTuningBaselineStore, TuningBaseline, TuningBaselineParts,
};
use super::support::{cipher, database_handle, json_value, overlay_with_general};
use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::ports::TuningGate;
use crate::config_boot::test_support::{capture_logs, secret_lookup};
use crate::deployment_sync::ports::DatabaseHandle;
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
        let pool = Pool::builder(manager).max_size(1).build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    async fn seed_router(&self, id: &str, model_name: &str, keywords: &str) {
        let params = format!(
            r#"{{"model":"auto_router/complexity_router/{model_name}","complexity_router_config":{{"code_keywords":{keywords}}}}}"#
        );
        let model_info = String::from("{}");
        let params_ref = params.as_str();
        let model_info_ref = model_info.as_str();
        let client = self.store.session().await.unwrap();
        client
            .execute(
                INSERT_MODEL_SQL,
                &[&id, &model_name, &params_ref, &model_info_ref],
            )
            .await
            .unwrap();
    }

    async fn seed_baseline_row(&self, value: &str) {
        let client = self.store.session().await.unwrap();
        client
            .execute(INSERT_BASELINE_SQL, &[&TUNING_BASELINE_PARAM_NAME, &value])
            .await
            .unwrap();
    }

    async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

fn gate(database: &Database, model_list: Option<&JsonValue>) -> TuningBaseline {
    let mut overlay = overlay_with_general(&json_value("{}"));
    if let Some(entries) = model_list {
        let mut snapshot = BTreeMap::new();
        let _previous = snapshot.insert(String::from("model_list"), entries.clone());
        overlay.config.replace_snapshot(&snapshot);
    }
    let handle = DatabaseHandle {
        store: Arc::clone(&database.store),
        availability: Arc::new(Availability::default()),
    };
    TuningBaseline::new(TuningBaselineParts {
        database: handle,
        overlay: Arc::new(AsyncMutex::new(overlay)),
        cipher: Arc::new(cipher()),
        warnings: Arc::new(Warnings::default()),
        secrets: secret_lookup(None),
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
    let tuning = gate(&database, None);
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
    let tuning = gate(&database, None);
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
    let model_list = json_value(
        r#"[{"model_name":"config-router","litellm_params":{"model":"auto_router/complexity_router/config-router","complexity_router_config":{"code_keywords":["c"]}}}]"#,
    );
    let tuning = gate(&database, Some(&model_list));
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
async fn the_first_boot_records_the_database_routers_baseline() {
    let (logs, _guard) = capture_logs();
    let database = Database::new().await;
    database
        .seed_router("model-a", "router-a", r#"["a"]"#)
        .await;
    let tuning = gate(&database, None);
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
    let store = PostgresTuningBaselineStore::new(Arc::clone(&database.store));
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
    let store = PostgresTuningBaselineStore::new(Arc::clone(&database.store));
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
    let store = PostgresTuningBaselineStore::new(Arc::clone(&database.store));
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
async fn a_missing_database_skips_the_gate_and_logs() {
    let (logs, _guard) = capture_logs();
    let tuning = TuningBaseline::new(TuningBaselineParts {
        database: database_handle(),
        overlay: Arc::new(AsyncMutex::new(overlay_with_general(&json_value("{}")))),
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
