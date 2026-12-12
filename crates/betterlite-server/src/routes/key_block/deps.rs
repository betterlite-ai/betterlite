use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::team::TeamBase;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry, AuditLogCallback,
    AuditTaskSpawner, TrackerSpawner,
};
use betterlite_server_base::audit_events::settings::{AuditSettings, ConfiguredAuditSettings};
use betterlite_server_base::audit_events::sink::{AuditEventSink, SystemAuditClock};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::key_block::error::KeyBlockError;
use betterlite_server_management::key_block::ports::{KeyBlockTeams, KeyCacheInvalidation};
use betterlite_server_management::key_events::audit::{KeyEventAudit, SinkScheduler};
use betterlite_server_management::key_info::access_support::{empty_team_lookup, team_lookup};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::health::{BufferCapture, CipherDecryptor, CompletionProbe, TokioTimer};
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::app::spend::cli_writer_store;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;

pub(in crate::routes) struct KeyBlockState {
    pub(super) database: Option<Arc<PostgresStore>>,
    pub(super) teams: TeamTable,
    pub(super) access: Arc<TeamAccess>,
    pub(super) audit: Arc<KeyEventAudit>,
    pub(super) invalidation: CacheInvalidation,
    pub(super) decryptor: CipherDecryptor,
    pub(super) capture: BufferCapture,
    pub(super) probe: CompletionProbe,
    pub(super) timer: TokioTimer,
    pub(super) notices: Arc<BugReportNotices>,
    pub(super) include_call_id_in_error_body: bool,
}

// get_team_object(check_db_only=True): the writer row, with no cache in front of it
pub(super) struct TeamTable {
    lookup: TeamLookup,
}

#[async_trait]
impl KeyBlockTeams for TeamTable {
    #[cfg_attr(test, mutants::skip)]
    async fn load(&self, team_id: &str) -> Result<TeamBase<String>, KeyBlockError> {
        let team = get_team_object(
            &self.lookup,
            TeamRequest {
                team_id,
                source: TeamSource::Writer,
                team_id_upsert: false,
            },
        )
        .await
        .map_err(|error| KeyBlockError::TeamLookup(Box::new(error)))?;
        Ok(team.team.fields.base)
    }
}

// B734's eviction logs its own warning and never fails the route; before a composition exists there is no cache to evict
pub(super) struct CacheInvalidation {
    pub(super) invalidation: Option<Arc<AuthInvalidation>>,
}

#[async_trait]
impl KeyCacheInvalidation for CacheInvalidation {
    #[cfg_attr(test, mutants::skip)]
    async fn delete_cache_key_object(&self, hashed_token: &str) -> Result<(), InvalidationError> {
        if let Some(invalidation) = self.invalidation.as_deref() {
            invalidation.delete_cache_key_object(hashed_token).await;
        }
        Ok(())
    }
}

// a proxy with no user lookup cannot prove org admin; its team admins still pass on the roster
struct DenyAllOrgRoles;

#[async_trait]
impl OrgRoles for DenyAllOrgRoles {
    #[cfg_attr(test, mutants::skip)]
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

struct NoCallbacks;

impl AuditCallbackRegistry for NoCallbacks {
    #[cfg_attr(test, mutants::skip)]
    fn resolve(&self, _name: &str) -> Option<Arc<dyn AuditLogCallback>> {
        None
    }

    #[cfg_attr(test, mutants::skip)]
    fn build_dedicated_s3_logger(
        &self,
        _params: &JsonValue,
    ) -> Result<Arc<dyn AuditLogCallback>, AuditCallbackError> {
        Err(AuditCallbackError::Failed)
    }
}

#[cfg_attr(test, mutants::skip)]
pub(in crate::routes) fn build(state: &Arc<ServerState>) -> Arc<KeyBlockState> {
    let database = cli_writer_store(state);
    let teams = team_table(state, database.as_deref());
    let access = team_access(state);
    let audit_store = audit_source(database.as_ref());
    let buffers = Arc::new(Mutex::new(Vec::new()));
    Arc::new(KeyBlockState {
        database,
        teams,
        access,
        audit: Arc::new(key_audit(state, &audit_store, &state.auth_key_lookup.tasks)),
        invalidation: CacheInvalidation {
            invalidation: Slot::composed(&state.auth_key_lookup)
                .map(|composed| Arc::clone(&composed.invalidation)),
        },
        decryptor: cipher_decryptor(state),
        capture: BufferCapture {
            buffers: Arc::clone(&buffers),
        },
        probe: CompletionProbe { buffers },
        timer: TokioTimer,
        notices: Arc::clone(&state.proxy_diagnostics.notices),
        include_call_id_in_error_body: state
            .config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body,
    })
}

#[cfg_attr(test, mutants::skip)]
fn team_table(state: &Arc<ServerState>, database: Option<&PostgresStore>) -> TeamTable {
    let Some(store) = database else {
        return TeamTable {
            lookup: empty_team_lookup(),
        };
    };
    TeamTable {
        lookup: team_lookup(
            store,
            state.config.sections.database_failures.deadline_seconds,
            TaskTracker::new(),
        ),
    }
}

#[cfg_attr(test, mutants::skip)]
fn team_access(state: &Arc<ServerState>) -> Arc<TeamAccess> {
    let users = state.auth_key_validation.user_lookup(state, None);
    Arc::new(users.map_or_else(
        || TeamAccess {
            org_roles: Arc::new(DenyAllOrgRoles),
        },
        TeamAccess::from,
    ))
}

#[cfg_attr(test, mutants::skip)]
fn audit_source(database: Option<&Arc<PostgresStore>>) -> PostgresStore {
    let Some(store) = database else {
        return PostgresStore { pool: None };
    };
    let row_store: &PostgresStore = store;
    PostgresStore::clone(row_store)
}

#[cfg_attr(test, mutants::skip)]
fn cipher_decryptor(state: &Arc<ServerState>) -> CipherDecryptor {
    CipherDecryptor {
        cipher: StoredCipher {
            settings: state.config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn key_audit(
    state: &Arc<ServerState>,
    store: &PostgresStore,
    tasks: &TaskTracker,
) -> KeyEventAudit {
    let settings: Arc<dyn AuditSettings> = Arc::new(ConfiguredAuditSettings {
        config: state.config.sections.audit_events.clone(),
        callbacks: Vec::new(),
    });
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
        tasks: tasks.clone(),
    });
    let new_id: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(|| Uuid::new_v4().to_string());
    let sink = Arc::new(AuditEventSink {
        settings: Arc::clone(&settings),
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoCallbacks),
            Arc::clone(&spawner),
        )),
        repository: Arc::new(PostgresAuditLogRepository {
            store: store.clone(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::clone(&new_id),
    });
    KeyEventAudit {
        settings,
        clock: Arc::new(SystemAuditClock),
        new_id,
        scheduler: Arc::new(SinkScheduler { sink, spawner }),
        litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    }
}
