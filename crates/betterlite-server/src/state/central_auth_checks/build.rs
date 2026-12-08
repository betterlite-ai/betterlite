mod memberships;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_end_users::postgres::DatabaseEndUsers;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::ports::SpendCounterCache;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_model_budgets::global_spend::GlobalSpendFetcher;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::{GatewayOrgCache, OrgCache, OrgStore};
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_prefetch::permission::store::{BoundedPermissionStore, PermissionTable};
use betterlite_auth::auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks};
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{GatewayTeamCache, TeamCache};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::central_auth_checks::fetch::CentralFetches;
use betterlite_auth::end_user_registry::EndUserRegistry;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_auth::team_budget_admission::sources::DefaultBudgetSource;
use betterlite_cache::backend::memory::MemoryCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::coordinator::EventDrivenCacheCoordinator;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use super::alerts::BudgetAlerts;
use super::collaborators;
use super::default_budget::DefaultBudgets;
use super::end_users::ProductionEndUsers;
use super::fetches::{EndUserRows, ProductionFetches};
use super::{CentralPorts, PortsInstall};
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

pub(crate) type GatewayCache = AuthCache<DualCache<LocalMemoryOps>>;

struct BuildParts<'build> {
    state: &'build Arc<ServerState>,
    slot: &'build PortsInstall,
    store: Option<&'build Arc<PostgresStore>>,
    tasks: &'build TaskTracker,
    cache: Arc<GatewayCache>,
    team_lookup: Arc<TeamLookup>,
    org: Arc<OrgLookup>,
    rows: Option<Arc<DatabaseEndUsers>>,
    users: Arc<UserLookup>,
    deadline_seconds: f64,
    max_end_user_budget_id: Option<String>,
}

pub(super) fn build(
    state: &Arc<ServerState>,
    slot: &PortsInstall,
    store: Option<&Arc<PostgresStore>>,
    tasks: &TaskTracker,
) -> Option<CentralPorts> {
    let settings = &state.end_user_identity.validation.settings;
    let cache = production_cache(&settings.cache)?;
    let parts = BuildParts {
        state,
        slot,
        store,
        tasks,
        team_lookup: team_lookup(state, store, &cache, settings, tasks)?,
        org: org_lookup(state, store, &cache, settings.deadline_seconds, tasks),
        rows: store.map(|writer| production_end_users(writer, settings.deadline_seconds, tasks)),
        users: user_lookup(store, &cache, settings, tasks)?,
        deadline_seconds: settings.deadline_seconds,
        max_end_user_budget_id: state.end_user_identity.max_end_user_budget_id.clone(),
        cache,
    };
    Some(central_ports(&parts))
}

fn central_ports(parts: &BuildParts<'_>) -> CentralPorts {
    let defaults = Arc::new(DefaultBudgets {
        rows: parts.rows.clone(),
        cache: Arc::clone(&parts.cache),
        max_end_user_budget_id: parts.max_end_user_budget_id.clone(),
    });
    let member_defaults: Arc<dyn DefaultBudgetSource> = Arc::<DefaultBudgets>::clone(&defaults);
    let collaborators = collaborators::build(collaborator_parts(parts, member_defaults));
    CentralPorts {
        fetches: fetches(parts),
        org: Arc::clone(&parts.org),
        team_lookup: Arc::clone(&parts.team_lookup),
        end_users: Arc::new(ProductionEndUsers {
            state: Arc::clone(parts.state),
            tasks: parts.tasks.clone(),
            rows: parts.rows.clone(),
        }),
        default_budget: defaults,
        metadata: Arc::new(CoreMetadata),
        counters: Arc::<SpendCounterScope>::clone(&parts.state.virtual_key_auth.counters),
        member_checks: Arc::clone(&collaborators.teams),
        collaborators,
    }
}

fn collaborator_parts<'build>(
    parts: &BuildParts<'build>,
    defaults: Arc<dyn DefaultBudgetSource>,
) -> collaborators::Parts<'build> {
    collaborators::Parts {
        state: parts.state,
        slot: parts.slot,
        store: parts.store,
        cache: Arc::<GatewayCache>::clone(&parts.cache),
        team_lookup: Arc::clone(&parts.team_lookup),
        org: Arc::clone(&parts.org),
        users: Arc::clone(&parts.users),
        memberships: parts.store.map(|writer| {
            memberships::lookup(&parts.cache, writer, parts.deadline_seconds, parts.tasks)
        }),
        defaults,
        deadline_seconds: parts.deadline_seconds,
        tasks: parts.tasks,
    }
}

fn fetches(parts: &BuildParts<'_>) -> Arc<dyn CentralFetches> {
    let global_spend = parts
        .store
        .and_then(|writer| global_spend(parts.slot, writer, parts.deadline_seconds, parts.tasks));
    Arc::new(ProductionFetches {
        team_lookup: Arc::clone(&parts.team_lookup),
        users: Some(Arc::clone(&parts.users)),
        org: Arc::clone(&parts.org),
        end_users: EndUserRows {
            rows: parts.rows.clone(),
            cache: Arc::clone(&parts.cache),
            registry: Arc::new(EndUserRegistry::new(
                parts.state.config.sections.end_user_registry.clone(),
            )),
            store: parts.store.cloned(),
            max_end_user_budget_id: parts.max_end_user_budget_id.clone(),
        },
        global_spend,
        max_budget: parts.state.auth_model_budgets.settings.max_budget,
    })
}

fn team_lookup(
    state: &Arc<ServerState>,
    store: Option<&Arc<PostgresStore>>,
    cache: &Arc<GatewayCache>,
    settings: &ResolverSettings,
    tasks: &TaskTracker,
) -> Option<Arc<TeamLookup>> {
    let invalidation = invalidation_writer(state, cache)?;
    let team_cache: Arc<dyn TeamCache> = Arc::new(GatewayTeamCache {
        cache: Arc::clone(cache),
        invalidation,
    });
    let database = store.map(|writer| TeamDatabase {
        store: Arc::new(DatabaseTeamStore {
            reader: writer.as_ref().clone(),
            writer: writer.as_ref().clone(),
            availability: Arc::new(Availability::default()),
            default_deadline_seconds: settings.deadline_seconds,
            tracker: Arc::new(tracker()),
            tasks: tasks.clone(),
        }),
        permission_reader: Arc::new(permission_store(writer, settings, tasks)),
        permission_writer: Arc::new(permission_store(writer, settings, tasks)),
    });
    Some(Arc::new(TeamLookup {
        cache: team_cache,
        permission_cache: Arc::<GatewayCache>::clone(cache),
        database,
        provisioner: None,
        cadence: Arc::new(Cadence::new(CADENCE_MAX_SIZE, Arc::new(WallClock))),
        in_memory_ttl: DEFAULT_IN_MEMORY_TTL,
    }))
}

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

fn global_spend(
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

pub(crate) fn permission_store(
    store: &Arc<PostgresStore>,
    settings: &ResolverSettings,
    tasks: &TaskTracker,
) -> BoundedPermissionStore<PermissionTable> {
    BoundedPermissionStore {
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

pub(crate) const fn tracker() -> DbLookupStallTracker<SystemClock> {
    DbLookupStallTracker {
        clock: SystemClock,
        last_hit: Mutex::new(None),
    }
}
