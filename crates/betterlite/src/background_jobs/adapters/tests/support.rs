use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use betterlite_server::state::auth_request_policy::RunningSettings;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

use crate::background_jobs::ports::SpendLockManager;
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::config_boot::raw_secret_manager::RawSecretManager;
use crate::config_boot::test_support::secret_lookup;
use crate::db_config_overlay::environ::{WORKER_LIMIT, Workers};
use crate::db_config_overlay::state::{OverlayState, RuntimeEffect, RuntimeSink, settings_mapping};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::Clock;

const CIPHER_KEY: &str = "b10290-test-key";

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[must_use]
pub(crate) fn json_value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("json value")
}

pub(crate) fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("an RFC 3339 instant")
        .with_timezone(&Utc)
}

pub(crate) struct FixedClock {
    now: DateTime<Utc>,
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.now
    }
}

pub(crate) fn fixed_clock(text: &str) -> Arc<dyn Clock> {
    Arc::new(FixedClock { now: utc(text) })
}

pub(crate) fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(CIPHER_KEY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(crate) fn database_handle() -> DatabaseHandle {
    DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    }
}

pub(crate) fn workers() -> Arc<Workers> {
    Arc::new(Workers {
        slots: Arc::new(Semaphore::new(WORKER_LIMIT)),
        live: Mutex::new(Vec::new()),
        drain: Mutex::new(None),
    })
}

pub(crate) struct NoopRuntime;

impl RuntimeSink for NoopRuntime {
    fn apply(&self, _effect: RuntimeEffect) {}
}

pub(crate) fn overlay_with_general(general: &JsonValue) -> OverlayState {
    let mut config = ProxyConfigState::new(PathBuf::from("/etc/betterlite/config.yaml"), true);
    config
        .general_settings
        .apply_db_row(DbRow::GeneralSettings, settings_mapping(Some(general)));
    let runtime: Arc<dyn RuntimeSink> = Arc::new(NoopRuntime);
    OverlayState {
        policy: Arc::new(RunningSettings::from(&config)),
        config: Arc::new(AsyncMutex::new(config)),
        secrets: RawSecretManager::new(secret_lookup(None), Arc::new(PythonHooks::new(None))),
        runtime,
        startup_pass_through: Vec::new(),
        warned_shadowed: BTreeSet::new(),
        cleanup: CleanupScheduleState::default(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LockCall {
    pub(crate) job_id: String,
    pub(crate) ttl: Option<i64>,
    pub(crate) allow_reentrant: bool,
}

pub(crate) struct RecordingSpendLock {
    answer: Option<bool>,
    calls: Mutex<Vec<LockCall>>,
}

impl RecordingSpendLock {
    pub(crate) fn new(answer: Option<bool>) -> Self {
        Self {
            answer,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn calls(&self) -> Vec<LockCall> {
        lock(&self.calls).clone()
    }
}

#[async_trait]
impl SpendLockManager for RecordingSpendLock {
    async fn acquire_lock(
        &self,
        cronjob_id: &str,
        ttl: Option<i64>,
        allow_reentrant: bool,
    ) -> Option<bool> {
        lock(&self.calls).push(LockCall {
            job_id: cronjob_id.to_owned(),
            ttl,
            allow_reentrant,
        });
        self.answer
    }

    async fn release_lock(&self, _cronjob_id: &str) {}
}

pub(crate) fn environment(key: Option<&str>) -> Arc<AsyncMutex<BTreeMap<String, String>>> {
    let mut values = BTreeMap::new();
    if let Some(secret) = key {
        let _previous = values.insert(String::from("OPENAI_ADMIN_KEY"), secret.to_owned());
    }
    Arc::new(AsyncMutex::new(values))
}
