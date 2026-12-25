use std::sync::Arc;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::ports::SpendCounterCache;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::{GatewayOrgCache, OrgCache, OrgStore};
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_prefetch::permission::store::{BoundedPermissionStore, PermissionTable};
use betterlite_auth::auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks};
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::database_replica::stores::RoutedStores;
use tokio_util::task::TaskTracker;

use super::{CACHE_MAX_SIZE_PER_ITEM_KIB, GatewayCache, tracker};
use crate::state::ServerState;
use crate::state::end_user_identity::{ResolverSettings, wall_clock};

// B734's cache_key_object writer over the gateway cache, shared by the team cache and the key lookup.
pub(crate) fn invalidation_writer(
    state: &Arc<ServerState>,
    cache: &Arc<GatewayCache>,
) -> Option<Arc<AuthInvalidation>> {
    let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?;
    let spend: Arc<dyn SpendCounterCache> =
        Arc::new(DualCache::new(Arc::new(memory), None, dual_settings()));
    Some(Arc::new(AuthInvalidation {
        auth: Arc::<GatewayCache>::clone(cache),
        usage: None,
        spend,
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: state.config.sections.auth_invalidation.access_group_ttl,
    }))
}

const fn dual_settings() -> DualCacheSettings {
    DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    }
}

// get_object_permission's ObjectPermissionRepository: use_writer is check_db_only, so the writer side never reads the replica
pub(crate) fn permission_store(
    stores: &RoutedStores,
    settings: &ResolverSettings,
    tasks: &TaskTracker,
    use_writer: bool,
) -> BoundedPermissionStore<PermissionTable> {
    BoundedPermissionStore {
        table: Arc::new(PermissionTable {
            reader: stores.reader.as_ref().clone(),
            writer: stores.writer.as_ref().clone(),
            availability: Arc::clone(&stores.availability),
            use_writer,
        }),
        context: ReadContext {
            default_deadline_seconds: settings.deadline_seconds,
            tracker: Arc::new(tracker()),
            tasks: tasks.clone(),
        },
    }
}

// The org port's lookup over the same optional database and gateway cache as the team lookup.
pub(super) fn org_lookup(
    state: &Arc<ServerState>,
    store: Option<&RoutedStores>,
    cache: &Arc<GatewayCache>,
    deadline_seconds: f64,
    tasks: &TaskTracker,
) -> Arc<OrgLookup> {
    let org_cache: Arc<dyn OrgCache> = Arc::new(GatewayOrgCache {
        cache: Arc::clone(cache),
    });
    Arc::new(OrgLookup {
        store: store.map(|stores| -> Arc<dyn OrgStore> {
            Arc::new(DatabaseOrgStore {
                reader: stores.reader.as_ref().clone(),
                writer: stores.writer.as_ref().clone(),
                availability: Arc::clone(&stores.availability),
                default_deadline_seconds: deadline_seconds,
                tracker: Arc::new(tracker()),
                tasks: tasks.clone(),
            })
        }),
        cache: org_cache,
        in_memory_ttl: state.config.sections.auth_org_lookup.in_memory_ttl,
    })
}
