use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_auth::auth_pubsub::message::Invalidation;
use betterlite_auth::auth_pubsub::publish::{
    PublishTasks, evict_and_broadcast as broadcast_to_peers, publish_invalidation,
};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::auth_cache::Settings as CacheSettings;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use crate::api::proxy_diagnostics::BugReportNotices;
use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

// betterlite-cache's MEMORY_MAX_SIZE_PER_ITEM_KIB, which is crate-private there
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

pub(crate) type KeyCache = AuthCache<DualCache<LocalMemoryOps>>;

pub(crate) struct KeyDeleteState {
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) jwt: Option<DatabaseJwtMappings>,
    pub(crate) cache: Arc<KeyCache>,
    pub(crate) invalidation: AuthInvalidation,
    pub(crate) availability: Availability,
    pub(crate) notices: Arc<BugReportNotices>,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn build(state: &Arc<ServerState>) -> Option<Arc<KeyDeleteState>> {
    let settings = state.config.sections.auth_cache;
    let cache = Arc::new(gateway_cache(
        Arc::new(LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?),
        Arc::new(LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?),
        None,
        dual_settings(&settings),
        settings.management_object_ttl,
    ));
    let invalidation = AuthInvalidation {
        auth: Arc::<KeyCache>::clone(&cache),
        usage: None,
        spend: Arc::new(DualCache::new(
            Arc::new(LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?),
            None,
            dual_settings(&settings),
        )),
        transport: Arc::new(LocalTransport {
            tasks: PublishTasks::default(),
        }),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: state.config.sections.auth_invalidation.access_group_ttl,
    };
    let database = cli_writer_store(state);
    let jwt = database.as_ref().map(|store| mappings(state, store));
    Some(Arc::new(KeyDeleteState {
        database,
        jwt,
        cache,
        invalidation,
        availability: Availability::default(),
        notices: Arc::clone(&state.proxy_diagnostics.notices),
    }))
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

#[cfg_attr(test, mutants::skip)]
fn mappings(state: &Arc<ServerState>, store: &Arc<PostgresStore>) -> DatabaseJwtMappings {
    DatabaseJwtMappings {
        reader: store.as_ref().clone(),
        default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
        tracker: Arc::new(DbLookupStallTracker {
            clock: DatabaseClock,
            last_hit: Mutex::new(None),
        }),
        tasks: TaskTracker::new(),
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

// B878's transport with no pub/sub endpoint: every eviction reaches this process's cache and no peer
struct LocalTransport {
    tasks: PublishTasks,
}

#[async_trait]
impl InvalidationTransport for LocalTransport {
    #[cfg_attr(test, mutants::skip)]
    async fn publish(&self, cache_key: &str, new_value: Option<f64>, ttl: Option<f64>) {
        let invalidation = Invalidation {
            cache_key: cache_key.to_owned(),
            new_value,
            ttl,
        };
        publish_invalidation::<RedisAuthPubSub>(&self.tasks, None, &invalidation).await;
    }

    #[cfg_attr(test, mutants::skip)]
    async fn evict_and_broadcast(&self, cache_keys: &[String], local: &dyn LocalEviction) {
        broadcast_to_peers::<RedisAuthPubSub>(cache_keys, local, &self.tasks, None).await;
    }
}
