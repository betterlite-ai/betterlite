use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_cache::gateway_cache;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::ports::AuthInvalidationCache;
use betterlite_auth::auth_invalidation::ports::SpendCounterCache;
use betterlite_auth::auth_invalidation::ports::UsageInvalidationCache;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_auth::auth_pubsub::message::Invalidation;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry, AuditLogCallback,
    AuditTaskSpawner, TrackerSpawner,
};
use betterlite_server_base::audit_events::settings::{AuditSettings, ConfiguredAuditSettings};
use betterlite_server_base::audit_events::sink::{AuditEventSink, SystemAuditClock};
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::key_events::audit::{KeyEventAudit, SinkScheduler};
use betterlite_server_management::team_member_delete::membership::SinkMembershipAudit;
use betterlite_server_management::team_member_delete::postgres::MEMBER_TX_TIMEOUT;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;
use crate::team_access::access::TeamAccess;

mod tests;

// betterlite-cache's MEMORY_MAX_SIZE_PER_ITEM_KIB, which is crate-private there
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;
const TEAM_MEMBERS_METRIC: &str = "litellm_team_members_metric";

type CacheClock = Arc<dyn Fn() -> f64 + Send + Sync>;

pub(crate) struct AuditStack {
    pub key_audit: KeyEventAudit,
    pub membership: SinkMembershipAudit,
}

pub(crate) struct Engine {
    pub store: Option<Arc<PostgresStore>>,
    pub access: Option<TeamAccess>,
    pub jwt: Option<Arc<DatabaseJwtMappings>>,
    pub invalidation: Option<AuthInvalidation>,
    pub inflight: MembershipInflight<()>,
    pub audit: Option<AuditStack>,
    pub gauge: GaugeField<NoOpMetric>,
    pub labels: PrometheusLabelSettings,
    pub timeout: Duration,
}

#[must_use]
pub(crate) fn build(state: &Arc<ServerState>) -> Engine {
    let store = cli_writer_store(state);
    let deadline = state.config.sections.database_failures.deadline_seconds;
    let jwt = store.as_ref().map(|store| {
        Arc::new(DatabaseJwtMappings {
            reader: store.as_ref().clone(),
            default_deadline_seconds: deadline,
            tracker: Arc::new(DbLookupStallTracker {
                clock: DatabaseClock,
                last_hit: Mutex::new(None),
            }),
            tasks: TaskTracker::new(),
        })
    });
    let access = state
        .auth_key_validation
        .user_lookup(state, None)
        .map(TeamAccess::from);
    let audit = store.as_ref().map(|store| audit_stack(state, store));
    Engine {
        store,
        access,
        jwt,
        invalidation: local_invalidation(state),
        inflight: MembershipInflight::default(),
        audit,
        gauge: GaugeField {
            metric_name: TEAM_MEMBERS_METRIC,
            supported_labels: vec!["team".to_owned(), "team_alias".to_owned()],
            collector: NoOpMetric,
        },
        labels: PrometheusLabelSettings::with_defaults(),
        timeout: MEMBER_TX_TIMEOUT,
    }
}

fn cache_clock() -> CacheClock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}

fn dual_settings(state: &Arc<ServerState>) -> DualCacheSettings {
    let settings = &state.config.sections.auth_cache;
    DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    }
}

// the server has no shared cache assembly yet, so the endpoint evicts the local tier it installs here
fn local_invalidation(state: &Arc<ServerState>) -> Option<AuthInvalidation> {
    let settings = &state.config.sections.auth_cache;
    let ordinary = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let key_objects = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let dual = dual_settings(state);
    let cache = gateway_cache(
        Arc::new(ordinary),
        Arc::new(key_objects),
        None,
        dual,
        settings.management_object_ttl,
    );
    let auth: Arc<dyn AuthInvalidationCache> = Arc::new(cache);
    let counter_memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let counters = Arc::new(DualCache::new(Arc::new(counter_memory), None, dual));
    let usage: Arc<dyn UsageInvalidationCache> = Arc::clone(&counters);
    let spend: Arc<dyn SpendCounterCache> = counters;
    Some(AuthInvalidation {
        auth,
        usage: Some(usage),
        spend,
        transport: Arc::new(LocalOnlyTransport),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: settings.management_object_ttl,
    })
}

struct LocalOnlyTransport;

#[async_trait]
impl InvalidationTransport for LocalOnlyTransport {
    async fn publish(&self, _cache_key: &str, _new_value: Option<f64>, _ttl: Option<f64>) {}

    async fn evict_and_broadcast(&self, cache_keys: &[String], local: &dyn LocalEviction) {
        for cache_key in cache_keys {
            let invalidation = Invalidation {
                cache_key: cache_key.clone(),
                new_value: None,
                ttl: None,
            };
            if let Err(error) = local.apply(invalidation) {
                tracing::warn!(
                    subject = cache_key.as_str(),
                    error = %error,
                    "Failed to evict cached entry {cache_key}; a stale object may be served until its TTL expires: {error}"
                );
            }
        }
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

fn audit_stack(state: &Arc<ServerState>, store: &Arc<PostgresStore>) -> AuditStack {
    let settings: Arc<dyn AuditSettings> = Arc::new(ConfiguredAuditSettings {
        config: state.config.sections.audit_events.clone(),
        callbacks: Vec::new(),
    });
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
        tasks: TaskTracker::new(),
    });
    let new_id: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(|| Uuid::new_v4().to_string());
    let sink = Arc::new(AuditEventSink {
        settings: Arc::clone(&settings),
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoCallbacks),
            Arc::clone(&spawner),
        )),
        repository: Arc::new(PostgresAuditLogRepository {
            store: store.as_ref().clone(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::clone(&new_id),
    });
    let key_audit = KeyEventAudit {
        settings,
        clock: Arc::new(SystemAuditClock),
        new_id,
        scheduler: Arc::new(SinkScheduler {
            sink: Arc::clone(&sink),
            spawner: Arc::clone(&spawner),
        }),
        litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    };
    let membership = SinkMembershipAudit { sink, spawner };
    AuditStack {
        key_audit,
        membership,
    }
}
