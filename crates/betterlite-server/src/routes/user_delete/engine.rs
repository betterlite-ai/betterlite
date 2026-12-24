use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::auth_cache::gateway_cache;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, SpendCounterCache, UsageInvalidationCache,
};
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_management::key_events::audit::KeyEventAudit;
use betterlite_server_management::user_delete::audit::SinkUserAudit;
use tokio_util::task::TaskTracker;

use crate::state::ServerState;
use crate::state::audit_sink;
use crate::state::shared::routed_stores;

mod tests;

const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

type CacheClock = Arc<dyn Fn() -> f64 + Send + Sync>;

pub(crate) struct Engine {
    pub store: Option<Arc<PostgresStore>>,
    pub jwt: Option<Arc<DatabaseJwtMappings>>,
    pub invalidation: Option<AuthInvalidation>,
    pub user_audit: Option<Arc<SinkUserAudit>>,
    pub key_audit: Option<Arc<KeyEventAudit>>,
}

#[cfg_attr(test, mutants::skip)]
#[must_use]
pub(crate) fn build(state: &Arc<ServerState>) -> Engine {
    let stores = routed_stores(state);
    let store = stores.as_ref().map(|routed| Arc::clone(&routed.writer));
    let deadline = state.config.sections.database_failures.deadline_seconds;
    let jwt = stores.map(|routed| {
        Arc::new(DatabaseJwtMappings {
            stores: routed,
            default_deadline_seconds: deadline,
            tracker: Arc::new(DbLookupStallTracker {
                clock: DatabaseClock,
                last_hit: Mutex::new(None),
            }),
            tasks: TaskTracker::new(),
        })
    });
    let audits = store.as_ref().map(|_writer| audit_stack(state));
    let (user_audit, key_audit) = match audits {
        Some((user, key)) => (Some(user), Some(key)),
        None => (None, None),
    };
    Engine {
        store,
        jwt,
        invalidation: local_invalidation(state),
        user_audit,
        key_audit,
    }
}

fn cache_clock() -> CacheClock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}

// the server has no shared cache assembly yet, so the route evicts the local tier it installs here
fn local_invalidation(state: &Arc<ServerState>) -> Option<AuthInvalidation> {
    let settings = &state.config.sections.auth_cache;
    let clock = cache_clock();
    let ordinary = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, Arc::clone(&clock)).ok()?;
    let key_objects = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, Arc::clone(&clock)).ok()?;
    let dual = DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    let cache = gateway_cache(
        Arc::new(ordinary),
        Arc::new(key_objects),
        None,
        dual,
        settings.management_object_ttl,
    );
    let auth: Arc<dyn AuthInvalidationCache> = Arc::new(cache);
    let counter_memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, clock).ok()?;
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
        access_group_ttl: settings.management_object_ttl,
    })
}

// the user and key audits write through the same sink, so one repository and one spawner serve both
fn audit_stack(state: &Arc<ServerState>) -> (Arc<SinkUserAudit>, Arc<KeyEventAudit>) {
    let parts = audit_sink::Slot::parts(state);
    let user_audit = Arc::new(SinkUserAudit {
        sink: Arc::clone(&parts.sink),
        spawner: Arc::clone(&parts.spawner),
        litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    });
    let key_audit = Arc::new(parts.key_audit());
    (user_audit, key_audit)
}
