use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_cache::gateway_cache;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, SpendCounterCache, UsageInvalidationCache,
};
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::auth_cache::Settings as CacheSettings;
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

// betterlite-cache's MEMORY_MAX_SIZE_PER_ITEM_KIB, which is crate-private there
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

pub(super) struct KeyBlockState {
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

// B734's eviction logs its own warning and never fails the route
pub(super) struct CacheInvalidation {
    invalidation: AuthInvalidation,
}

#[async_trait]
impl KeyCacheInvalidation for CacheInvalidation {
    #[cfg_attr(test, mutants::skip)]
    async fn delete_cache_key_object(&self, hashed_token: &str) -> Result<(), InvalidationError> {
        self.invalidation
            .delete_cache_key_object(hashed_token)
            .await;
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
pub(super) fn build(state: &Arc<ServerState>) -> Option<Arc<KeyBlockState>> {
    let database = cli_writer_store(state);
    let teams = team_table(state, database.as_deref());
    let access = team_access(state);
    let audit_store = audit_source(database.as_ref());
    let buffers = Arc::new(Mutex::new(Vec::new()));
    Some(Arc::new(KeyBlockState {
        database,
        teams,
        access,
        audit: Arc::new(key_audit(state, &audit_store, &state.auth_key_lookup.tasks)),
        invalidation: CacheInvalidation {
            invalidation: local_invalidation(state)?,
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
    }))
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

// the server has no shared cache assembly yet, so the route evicts the local tier it installs here
#[cfg_attr(test, mutants::skip)]
fn local_invalidation(state: &Arc<ServerState>) -> Option<AuthInvalidation> {
    let settings = &state.config.sections.auth_cache;
    let ordinary = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?;
    let key_objects = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?;
    let dual = dual_settings(settings);
    let cache = gateway_cache(
        Arc::new(ordinary),
        Arc::new(key_objects),
        None,
        dual,
        settings.management_object_ttl,
    );
    let auth: Arc<dyn AuthInvalidationCache> = Arc::new(cache);
    let counter_memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?;
    let counters = Arc::new(DualCache::new(Arc::new(counter_memory), None, dual));
    let cloned_counters = Arc::clone(&counters);
    let usage: Arc<dyn UsageInvalidationCache> = cloned_counters;
    let spend: Arc<dyn SpendCounterCache> = counters;
    Some(AuthInvalidation {
        auth,
        usage: Some(usage),
        spend,
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: state.config.sections.auth_invalidation.access_group_ttl,
    })
}

#[cfg_attr(test, mutants::skip)]
const fn dual_settings(settings: &CacheSettings) -> DualCacheSettings {
    DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    }
}

// the memory tiers expire by wall time; no Redis client is composed at this commit
#[cfg_attr(test, mutants::skip)]
fn wall_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}
