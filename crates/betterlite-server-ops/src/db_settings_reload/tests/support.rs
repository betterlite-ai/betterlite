use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::config_param_cache::ConfigParamCacheError;
use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_config::loader::EnvironmentLookup as _;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::websearch_request_hooks::Settings as WebsearchParams;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_faults::reconnect::DbReconnect;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::postgres_store::errors::DbError as NativeDbError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::table_ops::{DEFAULT_QUERY_TIMEOUT, TableOpsError};
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredValue};
use secrecy::{ExposeSecret as _, SecretString};
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;

use crate::db_settings_reload::SettingsReloader;
use crate::db_settings_reload::ports::{
    ConfigReadError, NoReconnect, OverrideReadError, SecretManagerSelection, SemanticFilterConfig,
    SemanticFilterReload, SettingsRowError, SettingsRows, WebsearchInterception,
};
use betterlite_server_management::config_override_support::environment::{
    EnvironmentSnapshot, RuntimeEnvironment,
};
use betterlite_server_management::config_override_support::models::OverrideKind;
use betterlite_server_management::config_override_support::state::{
    OverrideRuntimeState, SecretManagerInitError,
};
use betterlite_server_management::db_row_decrypt::warnings::Warnings;

const KEY: &str = "b8383-test-key";

pub(crate) fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(KEY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(crate) fn sealed(cipher: &DbCipher, text: &str) -> String {
    let stored = cipher
        .encrypt_value(
            StoredValue::<()>::Text(SecretString::from(text.to_owned())),
            None,
        )
        .unwrap();
    let StoredValue::Text(sealed) = stored else {
        panic!("a text value seals as text");
    };
    sealed.expose_secret().to_owned()
}

pub(crate) fn fault(message: &str) -> DbError {
    DbError {
        error_type: ErrorType::Connect,
        message: message.to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}

#[derive(Default)]
pub(crate) struct FakeRows {
    pub litellm_settings: Option<JsonValue>,
    pub vault: Option<JsonValue>,
    pub cyberark: Option<JsonValue>,
    pub fail: Option<DbError>,
    // fail only the first read, so a retried read can succeed
    pub fail_once: bool,
    pub calls: AtomicUsize,
}

impl FakeRows {
    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    pub(crate) fn litellm(settings: JsonValue) -> Self {
        Self::rows(Some(settings), None, None, None)
    }

    pub(crate) fn failing(error: DbError) -> Self {
        Self::rows(None, None, None, Some(error))
    }

    pub(crate) fn vault(config: JsonValue) -> Self {
        Self::rows(None, Some(config), None, None)
    }

    pub(crate) fn cyberark(config: JsonValue) -> Self {
        Self::rows(None, None, Some(config), None)
    }

    fn rows(
        litellm_settings: Option<JsonValue>,
        vault: Option<JsonValue>,
        cyberark: Option<JsonValue>,
        fail: Option<DbError>,
    ) -> Self {
        Self {
            litellm_settings,
            vault,
            cyberark,
            fail,
            fail_once: false,
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl SettingsRows for FakeRows {
    async fn litellm_settings(&self) -> Result<Option<JsonValue>, ConfigReadError> {
        self.fail.as_ref().map_or_else(
            || Ok(self.litellm_settings.clone()),
            |error| {
                Err(Box::new(SettingsRowError {
                    database: error.clone(),
                    source: ConfigParamCacheError::Table {
                        source: TableOpsError::NoDbConnected,
                    },
                }))
            },
        )
    }

    async fn config_override(
        &self,
        kind: OverrideKind,
    ) -> Result<Option<JsonValue>, OverrideReadError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = &self.fail
            && (!self.fail_once || call == 0)
        {
            return Err(Box::new(SettingsRowError {
                database: error.clone(),
                source: TableOpsError::NoDbConnected,
            }));
        }
        Ok(match kind {
            OverrideKind::HashicorpVault => self.vault.clone(),
            OverrideKind::CyberArk => self.cyberark.clone(),
        })
    }
}

pub(crate) enum SsoReply {
    Row(Option<String>),
    Transport,
    // transport on the first read only, the row on every later one
    Flaky(String),
    Failed,
}

pub(crate) struct FakeSso {
    pub reply: SsoReply,
    pub calls: AtomicUsize,
}

impl FakeSso {
    pub(crate) fn new(reply: SsoReply) -> Self {
        Self {
            reply,
            calls: AtomicUsize::new(0),
        }
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SsoSettingsRows for FakeSso {
    async fn stored_sso_settings(&self) -> Result<Option<String>, TableError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.reply {
            SsoReply::Row(text) => Ok(text.clone()),
            SsoReply::Transport => Err(TableError::Database(NativeDbError::NoDbConnected)),
            SsoReply::Flaky(_) if call == 0 => {
                Err(TableError::Database(NativeDbError::NoDbConnected))
            }
            SsoReply::Flaky(text) => Ok(Some(text.clone())),
            SsoReply::Failed => Err(TableError::MissingRow),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ReconnectResult {
    Reconnected,
    Declined,
    Failed,
}

pub(crate) struct FakeReconnect {
    pub result: ReconnectResult,
    pub reasons: Arc<Mutex<Vec<String>>>,
}

impl FakeReconnect {
    pub(crate) fn new(result: ReconnectResult) -> (Self, Arc<Mutex<Vec<String>>>) {
        let reasons = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                result,
                reasons: Arc::clone(&reasons),
            },
            reasons,
        )
    }
}

impl DbReconnect for FakeReconnect {
    fn reconnect_timeout_seconds(&self) -> Option<f64> {
        None
    }

    fn reconnect_lock_timeout_seconds(&self) -> Option<f64> {
        None
    }

    fn attempt_db_reconnect<'client>(
        &'client mut self,
        reason: &'client str,
        _timeout_seconds: f64,
        _lock_timeout_seconds: f64,
    ) -> Pin<Box<dyn Future<Output = Result<bool, DbError>> + Send + 'client>> {
        self.reasons
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(reason.to_owned());
        match self.result {
            ReconnectResult::Reconnected => Box::pin(async { Ok(true) }),
            ReconnectResult::Declined => Box::pin(async { Ok(false) }),
            ReconnectResult::Failed => Box::pin(async { Err(fault("the reconnect failed")) }),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct ControlLog {
    pub active: Arc<Mutex<Option<KeyManagementSystem>>>,
    pub initialized: Arc<Mutex<Vec<KeyManagementSystem>>>,
    pub environments: Arc<Mutex<Vec<EnvironmentSnapshot>>>,
    pub dropped: Arc<AtomicUsize>,
    pub fail: Arc<AtomicBool>,
}

impl ControlLog {
    pub(crate) fn initialized(&self) -> Vec<KeyManagementSystem> {
        self.initialized
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn environments(&self) -> Vec<EnvironmentSnapshot> {
        self.environments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn dropped(&self) -> usize {
        self.dropped.load(Ordering::SeqCst)
    }

    pub(crate) fn active(&self) -> Option<KeyManagementSystem> {
        *self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set_fail(&self, fail: bool) {
        self.fail.store(fail, Ordering::SeqCst);
    }

    pub(crate) fn reset(&self) {
        self.initialized
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.environments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.dropped.store(0, Ordering::SeqCst);
        self.fail.store(false, Ordering::SeqCst);
    }
}

struct FakeControl {
    control: ControlLog,
}

impl SecretManagerSelection for FakeControl {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        self.control.active()
    }

    fn drop_active_manager(&mut self) {
        self.control.dropped.fetch_add(1, Ordering::SeqCst);
        *self
            .control
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn initialize(
        &mut self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        self.control
            .initialized
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(kind);
        self.control
            .environments
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(environment.clone());
        if self.control.fail.load(Ordering::SeqCst) {
            return Err(SecretManagerInitError {
                message: "the fake secret manager is down".to_owned(),
            });
        }
        *self
            .control
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(kind);
        Ok(())
    }
}

pub(crate) fn reloader_with<Client>(
    control: &ControlLog,
    reconnect: Option<Client>,
) -> SettingsReloader<Client>
where
    Client: Send,
{
    SettingsReloader {
        cipher: Arc::new(cipher()),
        environment: RuntimeEnvironment::default(),
        control: Box::new(FakeControl {
            control: control.clone(),
        }),
        warnings: Arc::new(Warnings::default()),
        state: OverrideRuntimeState::default(),
        reconnect,
        last_websearch: None,
        last_semantic_filter: None,
        semantic_readiness_timeout: DEFAULT_QUERY_TIMEOUT,
    }
}

pub(crate) fn reloader(control: &ControlLog) -> SettingsReloader<NoReconnect> {
    reloader_with(control, None)
}

pub(crate) fn env_value<Client>(reloader: &SettingsReloader<Client>, name: &str) -> Option<String>
where
    Client: Send,
{
    reloader.environment.lookup(name)
}

#[derive(Default)]
pub(crate) struct FakeCallbacks {
    pub registered: AtomicBool,
    pub applied: Mutex<Vec<Option<WebsearchParams>>>,
}

impl FakeCallbacks {
    pub(crate) fn applied(&self) -> Vec<Option<WebsearchParams>> {
        self.applied
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl WebsearchInterception for FakeCallbacks {
    fn is_registered(&self) -> bool {
        self.registered.load(Ordering::SeqCst)
    }

    fn apply(&self, params: Option<&WebsearchParams>) {
        self.registered.store(params.is_some(), Ordering::SeqCst);
        self.applied
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(params.cloned());
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RebuildCall {
    pub config: SemanticFilterConfig,
    pub has_router: bool,
}

#[derive(Default)]
pub(crate) struct FakeFilter {
    pub ready: AtomicBool,
    pub registers: AtomicBool,
    pub rebuilds: Mutex<Vec<RebuildCall>>,
}

impl FakeFilter {
    pub(crate) fn rebuilds(&self) -> Vec<RebuildCall> {
        self.rebuilds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl<Router: ?Sized + Sync> SemanticFilterReload<Router> for FakeFilter {
    async fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    async fn rebuild(&self, config: &SemanticFilterConfig, router: Option<&Router>) -> bool {
        self.rebuilds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RebuildCall {
                config: config.clone(),
                has_router: router.is_some(),
            });
        self.registers.load(Ordering::SeqCst)
    }
}

pub(crate) struct TestRouter;

#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(crate) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        str::from_utf8(&bytes)
            .expect("the captured log lines are UTF-8")
            .to_owned()
    }

    pub(crate) fn count(&self, needle: &str) -> usize {
        self.contents().matches(needle).count()
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Captured {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

pub(crate) fn capture_logs() -> (Captured, DefaultGuard) {
    let buffer = Captured::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::TRACE)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
