#![cfg(test)]

use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::table_ops::TableSettings;
use betterlite_db::tool_spend::TokioPause;
use betterlite_server::proxy_logging::testing::proxy_logging;
use chrono::{TimeZone as _, Utc};

use crate::background_jobs::adapters::spend_flush::tests::support::Database;
use crate::background_jobs::bodies::ports::ReloadRowsPort as _;
use crate::db_config_overlay::runtime_sink::ProxyLoggingFailureSink;
use crate::db_config_overlay::runtime_sink::redaction::AlertRedactor;
use crate::db_object_sync::settings_reloads::ReloadPorts;
use crate::db_object_sync::settings_reloads::config_rows::ConfigReloadRows;
use crate::deployment_sync::ports::DatabaseHandle;

const BETA_HEADERS_PARAM: &str = "anthropic_beta_headers_reload_config";

fn reload_rows(database: &Database) -> ConfigReloadRows<LocalMemoryOps> {
    let handle = DatabaseHandle {
        store: Arc::clone(&database.store),
        reader: Arc::clone(&database.store),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| 1_000.0_f64);
    let memory = Arc::new(LocalMemoryOps::new(1024_i64, clock).unwrap());
    let config_cache = Arc::new(DualCache::new(
        memory,
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: 1000_usize,
            redis_delete_chunk_size: 1000_usize,
        },
    ));
    let logging = proxy_logging().unwrap().logging;
    ConfigReloadRows {
        handle,
        ports: ReloadPorts {
            clock: Arc::new(SystemWriteClock),
            pause: Arc::new(TokioPause),
            failures: Arc::new(ProxyLoggingFailureSink {
                logging,
                redactor: Arc::new(AlertRedactor::default()),
            }),
            settings: TableSettings::default(),
        },
        config_cache,
        config_ttl_seconds: 60.0_f64,
    }
}

#[tokio::test]
async fn reload_rows_read_and_clear_the_beta_header_row() {
    let database = Database::open().await;
    database
        .execute(
            r#"INSERT INTO "LiteLLM_Config" ("param_name", "param_value") VALUES ('anthropic_beta_headers_reload_config', '{"force_reload": true, "interval_hours": 5}'::jsonb)"#,
        )
        .await;
    let rows = reload_rows(&database);
    let seeded = rows.read_beta_headers().await.unwrap().unwrap();
    assert_eq!(seeded.param_name, BETA_HEADERS_PARAM);
    let initial =
        serde_json::from_str::<JsonData>(r#"{"force_reload": true, "interval_hours": 5}"#).unwrap();
    assert_eq!(seeded.param_value, initial);
    let cleared =
        serde_json::from_str::<JsonData>(r#"{"force_reload": false, "interval_hours": 5}"#)
            .unwrap();
    rows.write_beta_headers(cleared.clone()).await.unwrap();
    rows.evict_beta_headers().await.unwrap();
    let reread = rows.read_beta_headers().await.unwrap().unwrap();
    assert_eq!(reread.param_value, cleared);
    database.close().await;
}

#[tokio::test]
async fn reload_rows_record_the_cost_map_run() {
    let database = Database::open().await;
    database
        .execute(
            r#"INSERT INTO "LiteLLM_Config" ("param_name", "param_value") VALUES ('model_cost_map_reload_config', '{"interval_hours": 6}'::jsonb)"#,
        )
        .await;
    let rows = reload_rows(&database);
    let before = rows.read_schedule().await.unwrap().unwrap();
    assert_eq!(before.interval_hours, Some(6));
    assert_eq!(before.last_run_at, None);
    let ran_at = Utc.with_ymd_and_hms(2026, 5, 6, 4, 0, 0).single().unwrap();
    rows.record_run(ran_at).await.unwrap();
    let schedule = rows.read_schedule().await.unwrap().unwrap();
    assert_eq!(schedule.interval_hours, Some(6));
    assert_eq!(schedule.reload_revision, 0);
    assert_eq!(schedule.last_run_at, Some(ran_at));
    database.close().await;
}
