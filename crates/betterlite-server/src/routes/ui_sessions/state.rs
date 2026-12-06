use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::password_policy::Settings as PolicySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackConfig, AuditCallbackDispatcher, AuditCallbackError, AuditCallbackFuture,
    AuditCallbackRegistry, AuditLogCallback, AuditTaskSpawner,
};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{
    AuditEventSink, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::password_policy::breach::{
    BreachChecker, HIBP_RANGE_API_BASE, HIBP_TIMEOUT,
};
use betterlite_server_management::password_policy::hashing::{OsSalts, PasswordHasher};
use betterlite_server_management::ui_sessions::change::ChangePasswordDeps;
use betterlite_server_management::ui_sessions::logout::Logout;
use betterlite_server_management::ui_sessions::ports::{
    BreachScreening, PasswordHashing, SessionArchive, UiSessionAudit, UiSessionRows, UserPasswords,
};
use betterlite_server_management::ui_sessions::postgres::PostgresUiSessions;
use betterlite_server_management::ui_sessions::revoke::Revocation;
use uuid::Uuid;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

// scrypt holds 16 MiB per hash, so the pool bounds both CPU and memory.
const PASSWORD_HASH_WORKERS: usize = 4;

// The collaborators the two handlers read, resolved once when the router is built. The eviction port
// stays None until B734's key-object cache is wired; no cache exists in the server state yet.
pub(crate) struct UiSessionState {
    pub(crate) passwords: Option<Arc<dyn UserPasswords>>,
    pub(crate) rows: Option<Arc<dyn UiSessionRows>>,
    pub(crate) archive: Option<Arc<dyn SessionArchive>>,
    pub(crate) hasher: Arc<dyn PasswordHashing>,
    pub(crate) policy: PolicySettings,
    pub(crate) breach: Arc<dyn BreachScreening>,
    pub(crate) audit: Arc<dyn UiSessionAudit>,
}

impl UiSessionState {
    pub(crate) fn from_server(state: &Arc<ServerState>) -> Self {
        let store = cli_writer_store(state);
        let sessions = store.map(|store| Arc::new(PostgresUiSessions { store }));
        let passwords = sessions
            .as_ref()
            .map(|sessions| -> Arc<dyn UserPasswords> { Arc::clone(sessions) });
        let rows = sessions
            .as_ref()
            .map(|sessions| -> Arc<dyn UiSessionRows> { Arc::clone(sessions) });
        let archive = sessions
            .as_ref()
            .map(|sessions| -> Arc<dyn SessionArchive> { Arc::clone(sessions) });
        let policy = state.config.sections.password_policy.clone();
        let breach: Arc<dyn BreachScreening> = Arc::new(breach_checker(
            &state.shared.environment,
            policy.check_breached_passwords,
        ));
        let audit: Arc<dyn UiSessionAudit> = Arc::new(audit_sink(state));
        Self {
            passwords,
            rows,
            archive,
            hasher: Arc::new(PasswordHasher::new(OsSalts, PASSWORD_HASH_WORKERS)),
            policy,
            breach,
            audit,
        }
    }

    pub(crate) fn change_deps(&self) -> ChangePasswordDeps<'_> {
        ChangePasswordDeps {
            passwords: self.passwords.as_deref(),
            revocation: Revocation {
                sessions: self.rows.as_deref(),
                archive: self.archive.as_deref(),
                eviction: None,
            },
            hasher: self.hasher.as_ref(),
            policy: &self.policy,
            breach: self.breach.as_ref(),
            audit: Some(self.audit.as_ref()),
        }
    }

    pub(crate) fn logout_deps(&self) -> Logout<'_> {
        Logout {
            sessions: self.rows.as_deref(),
            archive: self.archive.as_deref(),
            eviction: None,
        }
    }
}

// B899's construction: one HIBP client for the router; a failure leaves the check failing open.
fn breach_checker(
    environment: &std::collections::BTreeMap<String, String>,
    enabled: bool,
) -> Option<BreachChecker> {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), environment)
        .inspect_err(|error| {
            tracing::warn!("HIBP client: the proxy environment is invalid: {error}")
        })
        .ok()
        .map(Arc::new)
        .and_then(|policy| {
            ProxiedClient::outbound(&policy)
                .inspect_err(|error| tracing::warn!("HIBP client could not be built: {error}"))
                .ok()
        });
    policy.map(|client| BreachChecker {
        client,
        base: HIBP_RANGE_API_BASE.to_owned(),
        timeout: HIBP_TIMEOUT,
        enabled,
    })
}

fn audit_sink(state: &Arc<ServerState>) -> AuditEventSink {
    let store = cli_writer_store(state).map(|store| (*store).clone());
    AuditEventSink {
        settings: Arc::new(ConfiguredAuditSettings {
            config: state.config.sections.audit_events.clone(),
            callbacks: Vec::<AuditCallbackConfig>::new(),
        }),
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(UnregisteredAuditCallbacks),
            Arc::new(TokioAuditSpawner),
        )),
        repository: Arc::new(LazyAuditRepository { store }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| Uuid::new_v4().to_string()),
    }
}

// The audit database is resolved per record, so a server that connects its writer later still audits.
struct LazyAuditRepository {
    store: Option<PostgresStore>,
}

#[async_trait]
impl AuditLogRepository for LazyAuditRepository {
    fn available(&self) -> bool {
        self.store.is_some()
    }

    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        let Some(store) = &self.store else {
            return Err(AuditRepositoryError::Unavailable);
        };
        PostgresAuditLogRepository {
            store: store.clone(),
        }
        .insert_audit_log(record)
        .await
    }
}

// B8872 owns the callback registry startup; until then a named callback resolves to nothing, as an
// unregistered logger does in LiteLLM.
struct UnregisteredAuditCallbacks;

impl AuditCallbackRegistry for UnregisteredAuditCallbacks {
    fn resolve(&self, _name: &str) -> Option<Arc<dyn AuditLogCallback>> {
        None
    }

    fn build_dedicated_s3_logger(
        &self,
        _params: &JsonValue,
    ) -> Result<Arc<dyn AuditLogCallback>, AuditCallbackError> {
        Err(AuditCallbackError::Failed)
    }
}

struct TokioAuditSpawner;

impl AuditTaskSpawner for TokioAuditSpawner {
    fn spawn(&self, task: AuditCallbackFuture) {
        tokio::spawn(task);
    }
}
