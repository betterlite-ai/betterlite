use std::sync::Arc;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::audit_events::callbacks::{AuditTaskSpawner, TrackerSpawner};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_management::password_policy::breach::{
    BreachChecker, HIBP_RANGE_API_BASE, HIBP_TIMEOUT,
};
use betterlite_server_management::password_policy::hashing::{OsSalts, PasswordHasher};
use betterlite_server_management::ui_sessions::ports::{BreachScreening, PasswordHashing};
use betterlite_server_management::ui_sessions::postgres::PostgresUiSessions;
use betterlite_server_management::user_update::store::{PostgresUserUpdates, WriteFieldsError};
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::audit::audit_sink;
use crate::app::spend::cli_writer_store;
use crate::key_persistence::writes::{WriteError, user_write};
use crate::state::ServerState;
use crate::state::central_auth_checks::build::GatewayCache;
use crate::state::central_auth_checks::build::stores::invalidation_writer;
use crate::state::end_user_identity::{production_cache, wall_clock};

pub(super) struct BulkState {
    pub server: Arc<ServerState>,
    pub store: Option<Arc<PostgresStore>>,
    pub cache: Option<Arc<GatewayCache>>,
    pub invalidation: Option<Arc<AuthInvalidation>>,
    pub checker: Arc<BreachChecker>,
    pub hashing: Arc<dyn PasswordHashing>,
    pub zones: TimeZoneDatabase,
    pub sessions: Option<Arc<PostgresUiSessions>>,
    pub spend: Option<Arc<DualCache<LocalMemoryOps>>>,
}

impl BulkState {
    #[cfg_attr(test, mutants::skip)]
    pub fn build(server: &Arc<ServerState>) -> Self {
        let cache = production_cache(&server.config.sections.auth_cache);
        let invalidation = cache
            .as_ref()
            .and_then(|shared| invalidation_writer(server, shared));
        let store = cli_writer_store(server);
        let sessions = store.as_ref().map(|writer| {
            Arc::new(PostgresUiSessions {
                store: Arc::clone(writer),
            })
        });
        Self {
            store,
            sessions,
            spend: spend_cache(server),
            cache,
            invalidation,
            checker: Arc::new(BreachChecker {
                client: server.shared.client.clone(),
                base: HIBP_RANGE_API_BASE.to_owned(),
                timeout: HIBP_TIMEOUT,
                enabled: server
                    .config
                    .sections
                    .password_policy
                    .check_breached_passwords,
            }),
            hashing: Arc::new(PasswordHasher::new(OsSalts, 4)),
            zones: TimeZoneDatabase::from_env(),
            server: Arc::clone(server),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    pub fn effects(
        &self,
        auth: UserAPIKeyAuth,
        caller: CallerIdentity,
        changed_by: Option<String>,
        tasks: TaskTracker,
    ) -> PostgresUserUpdates {
        let audit_spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner { tasks });
        let audit = self
            .store
            .as_ref()
            .map(|store| audit_sink(store, &self.server, Arc::clone(&audit_spawner)));
        let breach: Arc<dyn BreachScreening> = Arc::<BreachChecker>::clone(&self.checker);
        PostgresUserUpdates {
            store: self.store.clone(),
            policy: self.server.config.sections.password_policy.clone(),
            hashing: Arc::clone(&self.hashing),
            breach,
            flags: FeatureFlags {
                otel_v2_enabled: false,
            },
            cipher: StoredCipher {
                settings: self.server.config.general_settings.cipher.clone(),
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
            availability: Availability::default(),
            sessions: self.sessions.clone(),
            caller_auth: auth,
            changed_by,
            audit,
            audit_spawner,
            caller,
            proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
            invalidation: self.invalidation.clone(),
            spend_layers: self.spend.clone(),
            spend_batch: Arc::clone(&self.server.virtual_key_auth.counters),
            new_user_id: Arc::new(|| Uuid::new_v4().to_string()),
            write_fields: |patch| user_write(patch).map_err(write_error),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn write_error(error: WriteError) -> WriteFieldsError {
    match error {
        WriteError::UnknownKey { field } => WriteFieldsError::UnknownKey { field },
        WriteError::UnknownUser { field } => WriteFieldsError::UnknownUser { field },
        WriteError::Column { field } => WriteFieldsError::Column { field },
    }
}

#[cfg_attr(test, mutants::skip)]
fn spend_cache(state: &Arc<ServerState>) -> Option<Arc<DualCache<LocalMemoryOps>>> {
    let memory = LocalMemoryOps::new(1024, wall_clock()).ok()?;
    let config = &state.config.sections.auth_cache;
    Some(Arc::new(DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(config.gateway_memory_ttl),
            default_redis_ttl: config.gateway_redis_ttl,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    )))
}
