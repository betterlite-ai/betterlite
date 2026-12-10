use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::member_row_write::Settings as MemberSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::team_create::Settings as LegacyDefaults;
use betterlite_config::sections::team_fields::Settings as TeamFieldsSettings;
use betterlite_config::sections::team_limits::Settings as TeamLimitSettings;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{CipherSettings, OsNonces};
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry, AuditLogCallback,
    AuditTaskSpawner, TrackerSpawner,
};
use betterlite_server_base::audit_events::settings::{AuditSettings, ConfiguredAuditSettings};
use betterlite_server_base::audit_events::sink::{AuditEventSink, SystemAuditClock};
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::team_create::audit::SinkTeamCreateAudit;
use betterlite_server_management::team_fields::validation::TeamMetadataValidatorRegistry;
use betterlite_server_management::team_member_add_service::MEMBER_ADD_TX_TIMEOUT;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::api::proxy_diagnostics::BugReportNotices;
use crate::app::spend::cli_writer_store;
use crate::cost_estimate_route::deployments::DeploymentSet;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;

// Everything new_team reaches besides the request and its caller.
pub(crate) struct Engine {
    pub store: Option<Arc<PostgresStore>>,
    pub users: Option<Arc<UserLookup>>,
    pub invalidation: Option<Arc<AuthInvalidation>>,
    pub audit: Option<Arc<SinkTeamCreateAudit>>,
    pub cipher_settings: CipherSettings,
    pub availability: Availability,
    pub notices: Arc<BugReportNotices>,
    pub team_limits: TeamLimitSettings,
    pub legacy: LegacyDefaults,
    pub budget_reset: BudgetResetSettings,
    pub member_settings: MemberSettings,
    pub member_params: Option<DefaultUserParams>,
    pub metadata_settings: TeamFieldsSettings,
    pub validators: TeamMetadataValidatorRegistry,
    pub catalog: Option<DeploymentCatalog>,
    pub database: TimeZoneDatabase,
    pub proxy_admin_name: &'static str,
    pub timeout: Duration,
}

#[must_use]
pub(crate) fn build(state: &Arc<ServerState>) -> Engine {
    let store = cli_writer_store(state);
    let users = state.auth_key_validation.user_lookup(state, None);
    let audit = store.as_ref().map(|writer| team_audit(writer, state));
    let catalog = DeploymentSet::from_config(&state.config)
        .map(|set| set.catalog)
        .ok();
    Engine {
        store,
        users,
        invalidation: Slot::composed(&state.auth_key_lookup)
            .map(|composed| Arc::clone(&composed.invalidation)),
        audit,
        cipher_settings: state.config.general_settings.cipher.clone(),
        availability: Availability::default(),
        notices: Arc::clone(&state.proxy_diagnostics.notices),
        team_limits: state.config.sections.team_limits.clone(),
        legacy: state.config.sections.team_create.clone(),
        budget_reset: state.config.sections.budget_reset.clone(),
        member_settings: state.config.sections.member_row_write.clone(),
        member_params: state
            .config
            .sections
            .auth_user_lookup
            .default_internal_user_params
            .clone(),
        metadata_settings: state.config.sections.team_fields.clone(),
        validators: TeamMetadataValidatorRegistry::default(),
        catalog,
        database: TimeZoneDatabase::from_env(),
        proxy_admin_name: LITELLM_PROXY_ADMIN_NAME,
        timeout: MEMBER_ADD_TX_TIMEOUT,
    }
}

// The service takes the cipher by reference and the model repository by value, so each call builds its own.
pub(crate) fn fresh_cipher(settings: &CipherSettings) -> DbCipher {
    DbCipher {
        settings: settings.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

struct NoCallbacks;

impl AuditCallbackRegistry for NoCallbacks {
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

fn team_audit(store: &Arc<PostgresStore>, state: &Arc<ServerState>) -> Arc<SinkTeamCreateAudit> {
    let settings: Arc<dyn AuditSettings> = Arc::new(ConfiguredAuditSettings {
        config: state.config.sections.audit_events.clone(),
        callbacks: Vec::new(),
    });
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
        tasks: TaskTracker::new(),
    });
    let sink = Arc::new(AuditEventSink {
        settings,
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoCallbacks),
            Arc::clone(&spawner),
        )),
        repository: Arc::new(PostgresAuditLogRepository {
            store: store.as_ref().clone(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| Uuid::new_v4().to_string()),
    });
    Arc::new(SinkTeamCreateAudit { sink, spawner })
}
