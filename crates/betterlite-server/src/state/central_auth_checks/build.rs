use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::ports::{AuthInvalidationCache, SpendCounterCache};
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_model_budgets::global_spend::GlobalSpendFetcher;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::{GatewayOrgCache, OrgCache, OrgStore};
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_prefetch::permission::lookup::ObjectPermissionCache;
use betterlite_auth::auth_prefetch::permission::store::{BoundedPermissionStore, PermissionTable};
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{GatewayTeamCache, TeamCache};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::central_auth_checks::fetch::CentralFetches;
use betterlite_auth::central_auth_checks::input::CounterBatch;
use betterlite_auth::end_user_registry::EndUserRegistry;
use betterlite_cache::backend::memory::MemoryCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::coordinator::EventDrivenCacheCoordinator;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use super::alerts::BudgetAlerts;
use super::default_budget::DefaultBudgets;
use super::end_users::ProductionEndUsers;
use super::fetches::{EndUserRows, ProductionFetches};
use super::{CentralPorts, Slot};
use crate::auth::auth_common_checks::ports::CoreMetadata;
use crate::state::ServerState;
use crate::state::end_user_identity::{
    ResolverSettings, production_cache, production_end_users, user_lookup, wall_clock,
};

// litellm/constants.py: DEFAULT_IN_MEMORY_TTL = int(os.getenv("DEFAULT_IN_MEMORY_TTL", 5))
const DEFAULT_IN_MEMORY_TTL: i32 = 5;
// auth_checks.py's last_db_access_time bound, the same index the user lookup keeps
const CADENCE_MAX_SIZE: usize = 100;
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;
const GLOBAL_SPEND_COORDINATOR: &str = "[GLOBAL SPEND]";
const GLOBAL_SPEND_WAIT_SECONDS: u64 = 5;

type GatewayCache = AuthCache<DualCache<LocalMemoryOps>>;

pub(super) fn build(
    state: &Arc<ServerState>,
    slot: &Slot,
    store: Option<&Arc<PostgresStore>>,
    tasks: &TaskTracker,
) -> Option<CentralPorts> {
    let settings = state.end_user_identity.resolver_settings();
    let cache = production_cache(&settings.cache)?;
    let deadline_seconds = settings.deadline_seconds;
    let team_lookup = team_lookup(state, store, &cache, settings, tasks)?;
    let org = org_lookup(state, store, &cache, deadline_seconds, tasks);
    let rows = store.map(|store| production_end_users(store, deadline_seconds, tasks));
    let registry = Arc::new(EndUserRegistry::new(
        state.config.sections.end_user_registry.clone(),
    ));
    let users = user_lookup(store, &cache, settings, tasks)?;
    let max_end_user_budget_id = state.end_user_identity.max_end_user_budget_id.clone();
    let global_spend = match store {
        Some(store) => Some(global_spend(slot, store, deadline_seconds, tasks)?),
        None => None,
    };
    let fetches = Arc::new(ProductionFetches {
        team_lookup: Arc::clone(&team_lookup),
        users,
        org: Arc::clone(&org),
        end_users: EndUserRows {
            rows: rows.clone(),
            cache: Arc::clone(&cache),
            registry: Arc::clone(&registry),
            store: store.cloned(),
            max_end_user_budget_id: max_end_user_budget_id.clone(),
        },
        global_spend,
        max_budget: state.auth_model_budgets.settings.max_budget,
    }) as Arc<dyn CentralFetches>;
    Some(CentralPorts {
        fetches,
        org,
        team_lookup,
        end_users: Arc::new(ProductionEndUsers {
            state: Arc::clone(state),
            tasks: tasks.clone(),
            rows: rows.clone(),
        }),
        default_budget: Arc::new(DefaultBudgets {
            rows,
            cache,
            max_end_user_budget_id,
        }),
        metadata: Arc::new(CoreMetadata),
        counters: Arc::clone(&state.virtual_key_auth.counters) as Arc<dyn CounterBatch>,
    })
}

fn team_lookup(
    state: &Arc<ServerState>,
    store: Option<&Arc<PostgresStore>>,
    cache: &Arc<GatewayCache>,
    settings: &ResolverSettings,
    tasks: &TaskTracker,
) -> Option<Arc<TeamLookup>> {
    let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?;
    let spend: Arc<dyn SpendCounterCache> =
        Arc::new(DualCache::new(Arc::new(memory), None, dual_settings()));
    let invalidation = Arc::new(AuthInvalidation {
        auth: Arc::clone(cache) as Arc<dyn AuthInvalidationCache>,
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
    let database = store.map(|store| TeamDatabase {
        store: Arc::new(DatabaseTeamStore {
            reader: store.as_ref().clone(),
            writer: store.as_ref().clone(),
            availability: Arc::new(availability()),
            default_deadline_seconds: settings.deadline_seconds,
            tracker: Arc::new(tracker()),
            tasks: tasks.clone(),
        }),
        permission_reader: Arc::new(permission_store(store, settings, tasks)),
        permission_writer: Arc::new(permission_store(store, settings, tasks)),
    });
    Some(Arc::new(TeamLookup {
        cache: team_cache,
        permission_cache: Arc::clone(cache) as Arc<dyn ObjectPermissionCache>,
        database,
        provisioner: None,
        cadence: Arc::new(Cadence::new(CADENCE_MAX_SIZE, Arc::new(WallClock))),
        in_memory_ttl: DEFAULT_IN_MEMORY_TTL,
    }))
}

// the memory tiers expire by wall time, and the team cache's own budget of 1024 KiB matches the gateway cache
fn dual_settings() -> DualCacheSettings {
    DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    }
}

fn global_spend(
    slot: &Slot,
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
            availability: Arc::new(availability()),
            use_writer: false,
        }),
        context: ReadContext {
            default_deadline_seconds: settings.deadline_seconds,
            tracker: Arc::new(tracker()),
            tasks: tasks.clone(),
        },
    }
}

fn org_lookup(
    state: &Arc<ServerState>,
    store: Option<&Arc<PostgresStore>>,
    cache: &Arc<GatewayCache>,
    deadline_seconds: f64,
    tasks: &TaskTracker,
) -> Arc<OrgLookup> {
    let org_cache: Arc<dyn OrgCache> = Arc::new(GatewayOrgCache {
        cache: Arc::clone(cache),
    });
    let store = store.map(|store| {
        Arc::new(DatabaseOrgStore {
            reader: store.as_ref().clone(),
            writer: store.as_ref().clone(),
            availability: Arc::new(availability()),
            default_deadline_seconds: deadline_seconds,
            tracker: Arc::new(tracker()),
            tasks: tasks.clone(),
        }) as Arc<dyn OrgStore>
    });
    Arc::new(OrgLookup {
        store,
        cache: org_cache,
        in_memory_ttl: state.config.sections.auth_org_lookup.in_memory_ttl,
    })
}

fn availability() -> Availability {
    Availability::default()
}

fn tracker() -> DbLookupStallTracker<SystemClock> {
    DbLookupStallTracker {
        clock: SystemClock,
        last_hit: Mutex::new(None),
    }
}
