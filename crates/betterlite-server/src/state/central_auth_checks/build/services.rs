use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::ports::SpendCounterCache;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_model_budgets::global_spend::GlobalSpendFetcher;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::{GatewayOrgCache, OrgCache, OrgStore};
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_prefetch::permission::store::{BoundedPermissionStore, PermissionTable};
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{GatewayTeamCache, TeamCache};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_cache::backend::memory::MemoryCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::coordinator::EventDrivenCacheCoordinator;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use super::GatewayCache;
use super::tracker;
use crate::state::ServerState;
use crate::state::central_auth_checks::PortsInstall;
use crate::state::central_auth_checks::alerts::BudgetAlerts;
use crate::state::end_user_identity::{ResolverSettings, wall_clock};

// litellm/constants.py: DEFAULT_IN_MEMORY_TTL = int(os.getenv("DEFAULT_IN_MEMORY_TTL", 5))
const DEFAULT_IN_MEMORY_TTL: i32 = 5;
// auth_checks.py's last_db_access_time bound, the same index the user lookup keeps
const CADENCE_MAX_SIZE: usize = 100;
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;
const GLOBAL_SPEND_COORDINATOR: &str = "[GLOBAL SPEND]";
const GLOBAL_SPEND_WAIT_SECONDS: u64 = 5;

pub(super) fn team_lookup(
    state: &Arc<ServerState>,
    store: Option<&Arc<PostgresStore>>,
    cache: &Arc<GatewayCache>,
    settings: &ResolverSettings,
    tasks: &TaskTracker,
) -> Option<Arc<TeamLookup>> {
    let spend = spend_cache()?;
    let invalidation = Arc::new(AuthInvalidation {
        auth: Arc::<GatewayCache>::clone(cache),
        usage: None,
        spend,
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: state.config.sections.auth_invalidation.access_group_ttl,
    });
    let team_cache: Arc<dyn TeamCache> = Arc::new(GatewayTeamCache {
        cache: Arc::clone(cache),
        invalidation,
    });
    let database = store.map(|writer| team_database(writer, settings, tasks));
    Some(Arc::new(TeamLookup {
        cache: team_cache,
        permission_cache: Arc::<GatewayCache>::clone(cache),
        database,
        provisioner: None,
        cadence: Arc::new(Cadence::new(CADENCE_MAX_SIZE, Arc::new(WallClock))),
        in_memory_ttl: DEFAULT_IN_MEMORY_TTL,
    }))
}

fn spend_cache() -> Option<Arc<dyn SpendCounterCache>> {
    let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?;
    Some(Arc::new(DualCache::new(
        Arc::new(memory),
        None,
        dual_settings(),
    )))
}

fn team_database(
    store: &Arc<PostgresStore>,
    settings: &ResolverSettings,
    tasks: &TaskTracker,
) -> TeamDatabase {
    TeamDatabase {
        store: Arc::new(DatabaseTeamStore {
            reader: store.as_ref().clone(),
            writer: store.as_ref().clone(),
            availability: Arc::new(Availability::default()),
            default_deadline_seconds: settings.deadline_seconds,
            tracker: Arc::new(tracker()),
            tasks: tasks.clone(),
        }),
        permission_reader: Arc::new(permission_store(store, settings, tasks)),
        permission_writer: Arc::new(permission_store(store, settings, tasks)),
    }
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

pub(super) fn global_spend(
    slot: &PortsInstall,
    store: &Arc<PostgresStore>,
    deadline_seconds: f64,
    tasks: &TaskTracker,
) -> Option<GlobalSpendFetcher> {
    let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?;
    Some(GlobalSpendFetcher {
        rows: Arc::<PostgresStore>::clone(store),
        cache: Arc::new(MemoryCache { operations: memory }),
        coordinator: EventDrivenCacheCoordinator::new(
            GLOBAL_SPEND_COORDINATOR.to_owned(),
            Duration::from_secs(GLOBAL_SPEND_WAIT_SECONDS),
        ),
        tracker: Arc::new(tracker()),
        tasks: tasks.clone(),
        default_deadline_seconds: deadline_seconds,
        alerts: Arc::new(BudgetAlerts {
            alerts: Arc::clone(&slot.alerts),
            tasks: tasks.clone(),
        }),
    })
}

type Permissions = BoundedPermissionStore<PermissionTable>;

fn permission_store(
    store: &Arc<PostgresStore>,
    settings: &ResolverSettings,
    tasks: &TaskTracker,
) -> Permissions {
    Permissions {
        table: Arc::new(PermissionTable {
            reader: store.as_ref().clone(),
            writer: store.as_ref().clone(),
            availability: Arc::new(Availability::default()),
            use_writer: false,
        }),
        context: ReadContext {
            default_deadline_seconds: settings.deadline_seconds,
            tracker: Arc::new(tracker()),
            tasks: tasks.clone(),
        },
    }
}

pub(super) fn org_lookup(
    state: &Arc<ServerState>,
    store: Option<&Arc<PostgresStore>>,
    cache: &Arc<GatewayCache>,
    deadline_seconds: f64,
    tasks: &TaskTracker,
) -> Arc<OrgLookup> {
    let org_cache: Arc<dyn OrgCache> = Arc::new(GatewayOrgCache {
        cache: Arc::clone(cache),
    });
    Arc::new(OrgLookup {
        store: store.map(|writer| -> Arc<dyn OrgStore> {
            Arc::new(DatabaseOrgStore {
                reader: writer.as_ref().clone(),
                writer: writer.as_ref().clone(),
                availability: Arc::new(Availability::default()),
                default_deadline_seconds: deadline_seconds,
                tracker: Arc::new(tracker()),
                tasks: tasks.clone(),
            })
        }),
        cache: org_cache,
        in_memory_ttl: state.config.sections.auth_org_lookup.in_memory_ttl,
    })
}
