use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_cache::{AuthCache, AuthCacheError, gateway_cache};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, SpendCounterCache, UsageInvalidationCache,
};
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::password_policy::Settings as PolicySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{CipherSettings, OsNonces, StoredCipher};
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry, AuditLogCallback,
    AuditTaskSpawner, TrackerSpawner,
};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{AuditEventSink, SystemAuditClock};
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::management_effects::eviction::ManagementCacheEviction;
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

use crate::app::spend::cli_writer_store;
use crate::key_persistence::writes::user_write;
use crate::state::ServerState;

const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;
const PASSWORD_HASH_WORKERS: usize = 4;

// The collaborators one /user/update request reads, resolved once when the router is built.
pub(super) struct UserUpdateRouteState {
    pub(super) server: Arc<ServerState>,
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) cache: RouteCache,
    pub(super) invalidation: Option<Arc<AuthInvalidation>>,
    pub(super) spend_layers: Option<Arc<DualCache<LocalMemoryOps>>>,
    pub(super) counters: Arc<SpendCounterScope>,
    pub(super) sessions: Option<Arc<PostgresUiSessions>>,
    pub(super) audit: Option<Arc<AuditEventSink>>,
    pub(super) audit_spawner: Arc<dyn AuditTaskSpawner>,
    pub(super) policy: PolicySettings,
    pub(super) hashing: Arc<dyn PasswordHashing>,
    pub(super) breach: Arc<dyn BreachScreening>,
    pub(super) cipher: CipherSettings,
    pub(super) flags: FeatureFlags,
    pub(super) zones: TimeZoneDatabase,
}

// The wrapper deletes the caller's user row after a success; the same cache backs the broadcast eviction.
#[derive(Clone)]
pub(super) struct RouteCache(pub(super) Option<Arc<AuthCache<DualCache<LocalMemoryOps>>>>);

#[cfg_attr(test, mutants::skip)]
impl ManagementCacheEviction for RouteCache {
    type Error = AuthCacheError;

    fn delete_cache(&self, key: &str) -> Result<(), AuthCacheError> {
        match &self.0 {
            Some(cache) => cache.delete_cache(key),
            None => Ok(()),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
impl UserUpdateRouteState {
    pub(super) fn build(state: &Arc<ServerState>) -> Self {
        let store = cli_writer_store(state);
        let (cache, spend_layers, invalidation) = local_cache(state);
        let audit_spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
            tasks: TaskTracker::new(),
        });
        let policy = state.config.sections.password_policy.clone();
        let breach: Arc<dyn BreachScreening> = Arc::new(breach_checker(
            &state.shared.environment,
            policy.check_breached_passwords,
        ));
        Self {
            server: Arc::clone(state),
            audit: store
                .as_ref()
                .map(|writer| audit_sink(writer, state, Arc::clone(&audit_spawner))),
            sessions: store.as_ref().map(|writer| {
                Arc::new(PostgresUiSessions {
                    store: Arc::clone(writer),
                })
            }),
            cipher: state.config.general_settings.cipher.clone(),
            counters: Arc::clone(&state.virtual_key_auth.counters),
            store,
            cache,
            invalidation,
            spend_layers,
            audit_spawner,
            policy,
            hashing: Arc::new(PasswordHasher::new(OsSalts, PASSWORD_HASH_WORKERS)),
            breach,
            flags: FeatureFlags {
                otel_v2_enabled: false,
            },
            zones: TimeZoneDatabase::from_env(),
        }
    }
}

// The effects one request reaches; only the caller facts differ between requests.
#[cfg_attr(test, mutants::skip)]
pub(super) fn update_effects(
    state: &UserUpdateRouteState,
    auth: &UserAPIKeyAuth,
    caller: CallerIdentity,
) -> PostgresUserUpdates {
    PostgresUserUpdates {
        store: state.store.clone(),
        policy: state.policy.clone(),
        hashing: Arc::clone(&state.hashing),
        breach: Arc::clone(&state.breach),
        flags: state.flags,
        cipher: StoredCipher {
            settings: state.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
        availability: Availability::default(),
        sessions: state.sessions.clone(),
        caller_auth: auth.clone(),
        changed_by: None,
        audit: state.audit.clone(),
        audit_spawner: Arc::clone(&state.audit_spawner),
        caller,
        proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
        invalidation: state.invalidation.clone(),
        spend_layers: state.spend_layers.clone(),
        spend_batch: Arc::clone(&state.counters),
        // The binary's own row-to-column mapping, carrying the host's cause across the crate boundary.
        write_fields: |row| {
            user_write(row).map_err(|error| WriteFieldsError::Mapping {
                source: Box::new(error),
            })
        },
    }
}

#[cfg_attr(test, mutants::skip)]
fn cache_clock() -> Arc<dyn Fn() -> f64 + Send + Sync> {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}

type LocalCache = (
    RouteCache,
    Option<Arc<DualCache<LocalMemoryOps>>>,
    Option<Arc<AuthInvalidation>>,
);

// The server has no shared cache assembly yet, so the route installs and evicts its own local tiers.
#[cfg_attr(test, mutants::skip)]
fn local_cache(state: &Arc<ServerState>) -> LocalCache {
    let Some((cache, counters)) = build_cache(state) else {
        return (RouteCache(None), None, None);
    };
    let auth: Arc<dyn AuthInvalidationCache> = Arc::clone(&cache);
    let usage: Arc<dyn UsageInvalidationCache> = Arc::clone(&counters);
    let spend: Arc<dyn SpendCounterCache> = Arc::clone(&counters);
    let invalidation = AuthInvalidation {
        auth,
        usage: Some(usage),
        spend,
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: state.config.sections.auth_invalidation.access_group_ttl,
    };
    (
        RouteCache(Some(cache)),
        Some(counters),
        Some(Arc::new(invalidation)),
    )
}

#[cfg_attr(test, mutants::skip)]
fn build_cache(
    state: &Arc<ServerState>,
) -> Option<(
    Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    Arc<DualCache<LocalMemoryOps>>,
)> {
    let settings = &state.config.sections.auth_cache;
    let ordinary = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let key_objects = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let dual = DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    let cache = Arc::new(gateway_cache(
        Arc::new(ordinary),
        Arc::new(key_objects),
        None,
        dual,
        settings.management_object_ttl,
    ));
    let counter_memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let counters = Arc::new(DualCache::new(Arc::new(counter_memory), None, dual));
    Some((cache, counters))
}

// B899's construction: one HIBP client for the route; a building failure leaves the check failing open.
#[cfg_attr(test, mutants::skip)]
fn breach_checker(environment: &BTreeMap<String, String>, enabled: bool) -> Option<BreachChecker> {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), environment)
        .inspect_err(|error| {
            tracing::warn!("HIBP client: the proxy environment is invalid: {error}");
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

struct NoCallbacks;

#[cfg_attr(test, mutants::skip)]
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

#[cfg_attr(test, mutants::skip)]
fn audit_sink(
    store: &Arc<PostgresStore>,
    state: &Arc<ServerState>,
    spawner: Arc<dyn AuditTaskSpawner>,
) -> Arc<AuditEventSink> {
    Arc::new(AuditEventSink {
        settings: Arc::new(ConfiguredAuditSettings {
            config: state.config.sections.audit_events.clone(),
            callbacks: Vec::new(),
        }),
        callbacks: Arc::new(AuditCallbackDispatcher::new(Arc::new(NoCallbacks), spawner)),
        repository: Arc::new(PostgresAuditLogRepository {
            store: store.as_ref().clone(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| Uuid::new_v4().to_string()),
    })
}
