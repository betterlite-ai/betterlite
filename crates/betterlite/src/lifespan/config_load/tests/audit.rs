#![cfg(test)]
#![allow(
    clippy::disallowed_types,
    reason = "the audit tests hold the shared store slot start fills later and check rows written to the audit table"
)]
#![allow(
    clippy::too_many_lines,
    reason = "the audit startup scenario exercises the callback, the unavailable slot and the database write in one flow"
)]

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, OnceLock, PoisonError};

use betterlite_config::types::Config;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_server::app::callbacks::audit_startup::AuditStartupError;
use betterlite_server::shared_ports::secrets::production_secret_lookup;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::{AuditLogRepository as _, AuditRepositoryError};
use betterlite_server_management::audit::callbacks::AuditCallbackEntry;
use betterlite_server_management::audit::service::AuditService;
use betterlite_server_management::python_hooks::PythonHooks;
use chrono::DateTime;
use clap::Parser;
use deadpool_postgres::{GenericClient as _, Manager, Pool, Runtime};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::super::audit::{AuditInputs, SlotAuditRepository, start_audit};
use super::super::error::ConfigLoadError;
use super::support::{Workspace, proxied_client};
use crate::config_boot::test_support::capture_logs;
use crate::lifespan::router_boot::tests::support::{
    config_from, environment, inject, list, number, object, text,
};

const NOW: &str = "2024-05-06T07:08:09.123+00:00";
const BROKEN_MODULE: &str = "raise RuntimeError(\"the audit callback module cannot import\")\n";
const DISABLED_WARNING: &str = "'audit_log_callbacks' is configured but audit logging is not enabled. Audit log callbacks will not fire.";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["b10295-config-load-tests"])
        .url
        .map(SecretString::from)
}

struct Case {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Case {
    async fn new() -> Self {
        let fixture = PostgresFixture::provision_with_statements(
            test_url().as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .runtime(Runtime::Tokio1)
            .build()
            .unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

fn record(id: &str) -> AuditLogRecord {
    AuditLogRecord {
        id: id.to_owned(),
        updated_at: DateTime::parse_from_rfc3339(NOW).expect("the timestamp parses"),
        changed_by: None,
        changed_by_api_key: None,
        action: AuditAction::Created,
        table_name: AuditTable::Key,
        object_id: "key-1".to_owned(),
        before_value: None,
        updated_values: None,
    }
}

fn audit_inputs<'config>(
    config: &'config Config,
    environment: &'config BTreeMap<String, String>,
    hooks: &'config PythonHooks,
    store_slot: Arc<OnceLock<Arc<PostgresStore>>>,
) -> AuditInputs<'config> {
    AuditInputs {
        config,
        environment,
        secrets: Arc::new(production_secret_lookup(environment)),
        client: proxied_client(),
        tasks: TaskTracker::new(),
        shutdown: CancellationToken::new(),
        store_slot,
        python_hooks: hooks,
    }
}

async fn flush(service: &AuditService) {
    let _write_report = service.writes.flush().await;
    let _callback_report = service.delivery.worker.flush().await;
}

async fn start_without_callbacks(config: &Config) -> (Arc<AuditService>, PythonHooks) {
    let process_env = environment(&[]);
    let hooks = PythonHooks::new(None);
    let slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let service = start_audit(audit_inputs(config, &process_env, &hooks, slot))
        .await
        .expect("the audit service starts without callbacks");
    (service, hooks)
}

#[tokio::test]
async fn start_audit_installs_a_configured_callback_answers_unavailable_before_the_slot_fills_and_writes_after()
 {
    let workspace = Workspace::new();
    let module = workspace.recorder();
    let entry = format!("{module}.recorder");
    let source =
        format!("model_list: []\nlitellm_settings:\n  audit_log_callbacks:\n    - {entry}\n");
    let config = config_from(&source);
    let process_env = environment(&[]);
    let hooks = PythonHooks::new(Some(workspace.config_path.clone()));
    let slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let service = start_audit(audit_inputs(
        &config,
        &process_env,
        &hooks,
        Arc::clone(&slot),
    ))
    .await
    .expect("the audit service starts");
    assert!(service.settings.audit_log_callbacks_present);
    {
        let callbacks = service
            .callbacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(callbacks.len(), 1);
        match &callbacks[0] {
            AuditCallbackEntry::Python(hook) => assert_eq!(hook.value, entry),
            AuditCallbackEntry::Logger(_) | AuditCallbackEntry::Named(_) => {
                panic!("the configured dotted entry loads as a Python hook");
            }
        }
    }
    assert!(!service.repository.available());
    let (first_logs, first_guard) = capture_logs();
    service.create_audit_log_for_update(record("audit-1")).await;
    drop(first_guard);
    assert!(
        first_logs
            .contents()
            .contains("prisma_client is None, cannot write audit log to DB"),
        "{}",
        first_logs.contents()
    );
    flush(&service).await;
    let delivered = workspace.directory.path().join("delivered.txt");
    assert_eq!(
        fs::read_to_string(&delivered)
            .expect("the callback delivered")
            .trim(),
        "audit-1"
    );
    let case = Case::new().await;
    let _filled = slot.set(Arc::clone(&case.store));
    assert!(service.repository.available());
    service.create_audit_log_for_update(record("audit-2")).await;
    flush(&service).await;
    let delivered_text = fs::read_to_string(&delivered).expect("the callback delivered again");
    assert_eq!(
        delivered_text.lines().collect::<Vec<_>>(),
        vec!["audit-1", "audit-2"]
    );
    let session = case.store.session().await.expect("the database answers");
    let audit_id = "audit-2";
    let row = session
        .query_opt(
            "SELECT \"id\" FROM \"LiteLLM_AuditLog\" WHERE \"id\" = $1",
            &[&audit_id],
        )
        .await
        .expect("the audit row query runs");
    assert!(row.is_some());
    drop(session);
    service.shutdown().await;
    hooks.shutdown().await;
    case.close().await;
}

#[tokio::test]
async fn slot_audit_repository_answers_unavailable_until_the_store_has_a_pool() {
    let slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let repository = Arc::new(SlotAuditRepository {
        slot: Arc::clone(&slot),
    });
    assert!(!repository.available());
    let error = repository
        .insert_audit_log(&record("audit-slot"))
        .await
        .expect_err("an empty slot is unavailable");
    assert!(matches!(error, AuditRepositoryError::Unavailable));
    let _filled = slot.set(Arc::new(PostgresStore { pool: None }));
    assert!(!repository.available());
    let pool_less_error = repository
        .insert_audit_log(&record("audit-slot"))
        .await
        .expect_err("a pool-less store is unavailable");
    assert!(matches!(pool_less_error, AuditRepositoryError::Unavailable));
}

#[tokio::test]
async fn a_config_without_audit_callbacks_installs_no_callback_and_logs_nothing() {
    let config = config_from("model_list: []\n");
    let process_env = environment(&[]);
    let hooks = PythonHooks::new(None);
    let slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let (logs, guard) = capture_logs();
    let service = start_audit(audit_inputs(&config, &process_env, &hooks, slot))
        .await
        .expect("the audit service starts");
    drop(guard);
    assert!(!service.settings.audit_log_callbacks_present);
    assert!(
        service
            .callbacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
    let output = logs.contents();
    assert!(
        !output.contains("Initialized Audit Log Callbacks"),
        "{output}"
    );
    assert!(!output.contains(DISABLED_WARNING), "{output}");
    service.shutdown().await;
    hooks.shutdown().await;
}

#[tokio::test]
async fn a_named_audit_callback_is_installed_and_reported() {
    let config =
        config_from("model_list: []\nlitellm_settings:\n  audit_log_callbacks:\n    - otel\n");
    let process_env = environment(&[]);
    let hooks = PythonHooks::new(None);
    let slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let (logs, guard) = capture_logs();
    let service = start_audit(audit_inputs(&config, &process_env, &hooks, slot))
        .await
        .expect("the named callback installs");
    drop(guard);
    assert!(service.settings.audit_log_callbacks_present);
    {
        let callbacks = service
            .callbacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(callbacks.len(), 1);
        match &callbacks[0] {
            AuditCallbackEntry::Named(name) => assert_eq!(name, "otel"),
            AuditCallbackEntry::Logger(_) | AuditCallbackEntry::Python(_) => {
                panic!("a plain name installs as a named callback");
            }
        }
    }
    assert!(
        logs.contents().contains("Initialized Audit Log Callbacks"),
        "{}",
        logs.contents()
    );
    service.shutdown().await;
    hooks.shutdown().await;
}

#[tokio::test]
async fn a_null_litellm_settings_or_null_callback_list_installs_nothing() {
    let mut null_settings = config_from("model_list: []\n");
    inject(&mut null_settings, "litellm_settings", ConfigValue::Null);
    let (null_settings_service, null_settings_hooks) =
        start_without_callbacks(&null_settings).await;
    assert!(!null_settings_service.settings.audit_log_callbacks_present);
    assert!(
        null_settings_service
            .callbacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
    null_settings_service.shutdown().await;
    null_settings_hooks.shutdown().await;
    let mut null_list = config_from("model_list: []\n");
    inject(
        &mut null_list,
        "litellm_settings",
        object(vec![("audit_log_callbacks", ConfigValue::Null)]),
    );
    let (null_list_service, null_list_hooks) = start_without_callbacks(&null_list).await;
    assert!(!null_list_service.settings.audit_log_callbacks_present);
    assert!(
        null_list_service
            .callbacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
    null_list_service.shutdown().await;
    null_list_hooks.shutdown().await;
}

#[tokio::test]
async fn a_non_mapping_litellm_settings_is_refused() {
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "litellm_settings", text("not-a-mapping"));
    let process_env = environment(&[]);
    let hooks = PythonHooks::new(None);
    let slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let error = start_audit(audit_inputs(&config, &process_env, &hooks, slot))
        .await
        .err()
        .expect("the settings are refused");
    assert!(matches!(&error, ConfigLoadError::ConfigBoot(_)));
    assert_eq!(
        error.to_string(),
        "config field 'litellm_settings' must be a mapping"
    );
    hooks.shutdown().await;
}

#[tokio::test]
async fn a_non_list_audit_log_callbacks_value_is_refused() {
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "litellm_settings",
        object(vec![("audit_log_callbacks", text("otel"))]),
    );
    let process_env = environment(&[]);
    let hooks = PythonHooks::new(None);
    let slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let error = start_audit(audit_inputs(&config, &process_env, &hooks, slot))
        .await
        .err()
        .expect("the callback list is refused");
    assert!(matches!(&error, ConfigLoadError::ConfigBoot(_)));
    assert_eq!(
        error.to_string(),
        "reading litellm_settings.audit_log_callbacks failed"
    );
    hooks.shutdown().await;
    let mut mixed = config_from("model_list: []\n");
    inject(
        &mut mixed,
        "litellm_settings",
        object(vec![("audit_log_callbacks", list(vec![number(1)]))]),
    );
    let mixed_env = environment(&[]);
    let mixed_hooks = PythonHooks::new(None);
    let mixed_slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let mixed_error = start_audit(audit_inputs(&mixed, &mixed_env, &mixed_hooks, mixed_slot))
        .await
        .err()
        .expect("a non-string entry is refused");
    assert_eq!(
        mixed_error.to_string(),
        "reading litellm_settings.audit_log_callbacks failed"
    );
    mixed_hooks.shutdown().await;
}

#[tokio::test]
async fn an_environment_false_disables_audit_logging_and_warns_about_callbacks() {
    let config = config_from("model_list: []\nlitellm_settings:\n  audit_log_callbacks: []\n");
    let process_env = environment(&[("LITELLM_STORE_AUDIT_LOGS", "false")]);
    let hooks = PythonHooks::new(None);
    let slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let (logs, guard) = capture_logs();
    let service = start_audit(audit_inputs(&config, &process_env, &hooks, slot))
        .await
        .expect("the audit service starts");
    drop(guard);
    assert_eq!(service.settings.config.store_audit_logs_env, Some(false));
    assert!(service.settings.audit_log_callbacks_present);
    let output = logs.contents();
    assert!(output.contains(DISABLED_WARNING), "{output}");
    assert!(
        !output.contains("Initialized Audit Log Callbacks"),
        "{output}"
    );
    let (write_logs, write_guard) = capture_logs();
    service
        .create_audit_log_for_update(record("audit-disabled"))
        .await;
    drop(write_guard);
    assert!(
        !write_logs
            .contents()
            .contains("prisma_client is None, cannot write audit log to DB"),
        "{}",
        write_logs.contents()
    );
    assert!(
        !write_logs.contents().contains("creating audit log"),
        "{}",
        write_logs.contents()
    );
    service.shutdown().await;
    hooks.shutdown().await;
}

#[tokio::test]
async fn store_audit_logs_true_overrides_the_environment_false() {
    let config = config_from(
        "model_list: []\nlitellm_settings:\n  store_audit_logs: true\n  audit_log_callbacks: []\n",
    );
    let process_env = environment(&[("LITELLM_STORE_AUDIT_LOGS", "false")]);
    let hooks = PythonHooks::new(None);
    let slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let (logs, guard) = capture_logs();
    let service = start_audit(audit_inputs(&config, &process_env, &hooks, slot))
        .await
        .expect("the audit service starts");
    drop(guard);
    assert_eq!(service.settings.config.store_audit_logs, Some(true));
    assert_eq!(service.settings.config.store_audit_logs_env, Some(false));
    assert!(service.settings.audit_log_callbacks_present);
    let output = logs.contents();
    assert!(
        output.contains("Initialized Audit Log Callbacks"),
        "{output}"
    );
    assert!(!output.contains(DISABLED_WARNING), "{output}");
    service.shutdown().await;
    hooks.shutdown().await;
}

#[tokio::test]
async fn a_broken_audit_callback_stops_startup_with_the_entry_name() {
    let workspace = Workspace::new();
    workspace.file("b10295_broken.py", BROKEN_MODULE);
    let config = config_from(
        "model_list: []\nlitellm_settings:\n  audit_log_callbacks:\n    - b10295_broken.handler\n",
    );
    let process_env = environment(&[]);
    let hooks = PythonHooks::new(Some(workspace.config_path.clone()));
    let slot: Arc<OnceLock<Arc<PostgresStore>>> = Arc::new(OnceLock::new());
    let error = start_audit(audit_inputs(&config, &process_env, &hooks, slot))
        .await
        .err()
        .expect("the callback load fails");
    assert!(matches!(&error, ConfigLoadError::AuditStartup(_)));
    assert_eq!(
        error.to_string(),
        "could not load the audit_log_callbacks entry \"b10295_broken.handler\""
    );
    let ConfigLoadError::AuditStartup(source) = error else {
        panic!("the error is the audit startup error");
    };
    match source.as_ref() {
        AuditStartupError::Load { entry, .. } => assert_eq!(entry, "b10295_broken.handler"),
    }
    hooks.shutdown().await;
}
