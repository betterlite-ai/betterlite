use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Json;
use axum::body::to_bytes;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::settings_rules::{JsonValue, Section};
use betterlite_config::sections::settings::settings_store::SettingsStore;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::audit_events::identity::CallerIdentity;

use crate::jobs::ptu::attribution::PtuAttribution;
use crate::ui_settings_routes::config::SharedSettingsStore;
use crate::ui_settings_routes::error::UiSettingsRouteError;
use crate::ui_settings_routes::ports::{UiSettingsAudit, UiSettingsCache, UiSettingsStore};
use crate::ui_settings_routes::state::UiSettingsRoutesState;
use crate::ui_settings_state::derived::PtuCostFlag;

pub(super) fn settings(text: &str) -> UiSettingsDict {
    serde_json::from_str(text).expect("the settings parse")
}

pub(super) fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the JSON parses")
}

pub(super) fn shared_config(yaml: &str, store_model_in_db: bool) -> Arc<SharedSettingsStore> {
    let mut config_store = SettingsStore::from(Section::GeneralSettings);
    config_store.load_yaml(settings(yaml));
    Arc::new(SharedSettingsStore::new(config_store, store_model_in_db))
}

pub(super) async fn response_parts<T>(result: Result<T, UiSettingsRouteError>) -> (u16, JsonValue)
where
    T: serde::Serialize,
{
    let response: Response = match result {
        Ok(body) => Json(body).into_response(),
        Err(error) => error.into_response(),
    };
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("the body reads");
    let body = serde_json::from_slice(&bytes).expect("the body is JSON");
    (status, body)
}

fn malformed() -> serde_json::Error {
    serde_json::from_str::<UiSettingsDict>("{").expect_err("the stored row is malformed")
}

pub(super) struct FakeStore {
    row: Mutex<Option<String>>,
    writes: Mutex<Vec<String>>,
    deny_reads: AtomicBool,
    deny_writes: AtomicBool,
    deny_transport: AtomicBool,
}

impl FakeStore {
    pub(super) fn new(row: Option<&str>) -> Self {
        Self {
            row: Mutex::new(row.map(str::to_owned)),
            writes: Mutex::new(Vec::new()),
            deny_reads: AtomicBool::new(false),
            deny_writes: AtomicBool::new(false),
            deny_transport: AtomicBool::new(false),
        }
    }

    pub(super) fn writes(&self) -> Vec<String> {
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn deny_reads(&self) {
        self.deny_reads.store(true, Ordering::SeqCst);
    }

    pub(super) fn deny_transport(&self) {
        self.deny_transport.store(true, Ordering::SeqCst);
    }

    pub(super) fn deny_writes(&self) {
        self.deny_writes.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl UiSettingsStore for FakeStore {
    async fn stored_ui_settings(&self) -> Result<Option<String>, TableError> {
        if self.deny_transport.load(Ordering::SeqCst) {
            return Err(TableError::Database(DbError::NoDbConnected));
        }
        if self.deny_reads.load(Ordering::SeqCst) {
            return Err(TableError::Row(malformed()));
        }
        Ok(self
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn upsert_ui_settings(&self, settings: &str) -> Result<(), TableError> {
        if self.deny_writes.load(Ordering::SeqCst) {
            return Err(TableError::MissingRow);
        }
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(settings.to_owned());
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(settings.to_owned());
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct FakeCache {
    pub(super) calls: Mutex<Vec<(UiSettingsDict, f64)>>,
}

impl FakeCache {
    pub(super) fn calls(&self) -> Vec<(UiSettingsDict, f64)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl UiSettingsCache for FakeCache {
    async fn store(&self, settings: &UiSettingsDict, ttl: f64) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((settings.clone(), ttl));
    }
}

#[derive(Default)]
pub(super) struct FakeAudit {
    pub(super) calls: Mutex<Vec<(UiSettingsDict, UiSettingsDict, CallerIdentity)>>,
}

impl FakeAudit {
    pub(super) fn calls(&self) -> Vec<(UiSettingsDict, UiSettingsDict, CallerIdentity)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl UiSettingsAudit for FakeAudit {
    fn schedule_patch(
        &self,
        before: &UiSettingsDict,
        after: &UiSettingsDict,
        caller: &CallerIdentity,
    ) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((before.clone(), after.clone(), caller.clone()));
    }
}

#[derive(Clone, Copy)]
pub(super) enum PtuSetup {
    Unset,
    ConfiguredDisabled,
    ConfiguredEnabled,
    EnabledUnconfigured,
}

pub(super) struct FakePtu {
    enabled: AtomicBool,
    configured: AtomicBool,
}

impl FakePtu {
    pub(super) fn new(setup: PtuSetup) -> Self {
        let (enabled, configured) = match setup {
            PtuSetup::Unset => (false, false),
            PtuSetup::ConfiguredDisabled => (false, true),
            PtuSetup::ConfiguredEnabled => (true, true),
            PtuSetup::EnabledUnconfigured => (true, false),
        };
        Self {
            enabled: AtomicBool::new(enabled),
            configured: AtomicBool::new(configured),
        }
    }
}

#[async_trait]
impl PtuAttribution for FakePtu {
    async fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }
}

impl PtuCostFlag for FakePtu {
    fn configured(&self) -> bool {
        self.configured.load(Ordering::SeqCst)
    }
}

pub(super) struct Harness {
    pub(super) store: Arc<FakeStore>,
    pub(super) cache: Arc<FakeCache>,
    pub(super) audit: Arc<FakeAudit>,
    pub(super) config: Arc<SharedSettingsStore>,
    pub(super) state: UiSettingsRoutesState,
}

impl Harness {
    pub(super) fn new(row: Option<&str>, yaml: &str, store_model_in_db: bool) -> Self {
        Self::with_parts(row, shared_config(yaml, store_model_in_db), PtuSetup::Unset)
    }

    pub(super) fn with_parts(
        row: Option<&str>,
        config: Arc<SharedSettingsStore>,
        ptu_setup: PtuSetup,
    ) -> Self {
        let store = Arc::new(FakeStore::new(row));
        let cache = Arc::new(FakeCache::default());
        let audit = Arc::new(FakeAudit::default());
        let ptu = Arc::new(FakePtu::new(ptu_setup));
        let state = UiSettingsRoutesState {
            store: Some(Arc::<FakeStore>::clone(&store)),
            config: Arc::<SharedSettingsStore>::clone(&config),
            cache: Arc::<FakeCache>::clone(&cache),
            audit: Arc::<FakeAudit>::clone(&audit),
            ptu,
        };
        Self {
            store,
            cache,
            audit,
            config,
            state,
        }
    }
}
