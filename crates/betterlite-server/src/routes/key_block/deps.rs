use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::team_rows::team::TeamBase;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::key_block::error::KeyBlockError;
use betterlite_server_management::key_block::ports::{KeyBlockTeams, KeyCacheInvalidation};
use betterlite_server_management::key_events::audit::KeyEventAudit;
use betterlite_server_management::key_info::access_support::{empty_team_lookup, team_lookup};
use betterlite_server_management::model_alerts::key_event::KeyEventAlerts;
use tokio_util::task::TaskTracker;

use super::health::{BufferCapture, CipherDecryptor, CompletionProbe, TokioTimer};
use crate::alerting::bindings::ports::RuntimeAlertSender;
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;
use crate::state::shared::routed_stores;

pub(in crate::routes) struct KeyBlockState {
    pub(super) database: Option<RoutedStores>,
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
    pub(super) alerts: KeyEventAlerts<RuntimeAlertSender>,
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

#[cfg_attr(test, mutants::skip)]
pub(in crate::routes) fn build(state: &Arc<ServerState>) -> Arc<KeyBlockState> {
    let database = routed_stores(state);
    let teams = team_table(state, database.as_ref());
    let access = team_access(state);
    let parts = &state.audit_sink.parts;
    let buffers = Arc::new(Mutex::new(Vec::new()));
    Arc::new(KeyBlockState {
        database,
        teams,
        access,
        audit: Arc::new(parts.key_audit()),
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
        alerts: KeyEventAlerts {
            sender: RuntimeAlertSender {
                runtime: state.shared.proxy_logging.slack_alerting(),
            },
        },
    })
}

#[cfg_attr(test, mutants::skip)]
fn team_table(state: &Arc<ServerState>, database: Option<&RoutedStores>) -> TeamTable {
    let Some(stores) = database else {
        return TeamTable {
            lookup: empty_team_lookup(),
        };
    };
    TeamTable {
        lookup: team_lookup(
            stores,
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
fn cipher_decryptor(state: &Arc<ServerState>) -> CipherDecryptor {
    CipherDecryptor {
        cipher: StoredCipher {
            settings: state.config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
    }
}
