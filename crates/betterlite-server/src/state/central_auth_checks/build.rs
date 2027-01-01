mod memberships;
pub(crate) mod stores;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_end_users::postgres::DatabaseEndUsers;
use betterlite_auth::auth_model_budgets::global_spend::GlobalSpendFetcher;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{GatewayTeamCache, TeamCache};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::store::DatabaseUserStore;
use betterlite_auth::central_auth_checks::fetch::CentralFetches;
use betterlite_auth::end_user_registry::EndUserRegistry;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_auth::team_budget_admission::sources::DefaultBudgetSource;
use betterlite_cache::backend::memory::MemoryCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::coordinator::EventDrivenCacheCoordinator;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_server_management::key_info::spend::OwnedDurations;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use self::stores::{invalidation_writer, org_lookup, permission_store};
use super::alerts::BudgetAlerts;
use super::budget_rows::ProxyBudget;
use super::collaborators::{self, CheckCollaborators};
use super::default_budget::DefaultBudgets;
use super::end_users::ProductionEndUsers;
use super::fetches::{EndUserRows, ProductionFetches};
use super::{CentralPorts, PortsInstall};
use crate::auth::auth_common_checks::ports::CoreMetadata;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;
use crate::state::budget_admission_handoff::counters::ReservationCounters;
use crate::state::end_user_identity::{
    ResolverSettings, production_cache, user_lookup, wall_clock,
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
    store: Option<&'build RoutedStores>,
    tasks: &'build TaskTracker,
    cache: Arc<GatewayCache>,
    team_lookup: Arc<TeamLookup>,
    org: Arc<OrgLookup>,
    rows: Option<Arc<DatabaseEndUsers>>,
    users: Arc<UserLookup>,
    deadline_seconds: f64,
    max_end_user_budget_id: Option<String>,
}

// These three concrete stores have different lookup traits but the same routed database inputs.
macro_rules! serving_store {
    ($kind:ident, $state:ident, $stores:ident, $settings:ident, $tasks:ident) => {
        Arc::new($kind {
            reader: $stores.reader.as_ref().clone(),
            writer: $stores.writer.as_ref().clone(),
            availability: Arc::clone(&$stores.availability),
            default_deadline_seconds: $settings.deadline_seconds,
            tracker: Arc::clone(&$state.lookup_stalls),
            tasks: $tasks.clone(),
        })
    };
}

pub(super) fn build(
    state: &Arc<ServerState>,
    slot: &PortsInstall,
    store: Option<&RoutedStores>,
    tasks: &TaskTracker,
) -> Option<CentralPorts> {
    let settings = &state.end_user_identity.validation.settings;
    // The auth path reads the slot's cache, and the management routes evict it, so the readers here share it.
    let cache = Slot::composed(&state.auth_key_lookup)
        .map(|composed| Arc::clone(&composed.cache))
        .or_else(|| production_cache(&settings.cache))?;
    let mut parts = BuildParts {
        state,
        slot,
        store,
        tasks,
        team_lookup: team_lookup(state, store, &cache, settings, tasks)?,
        org: org_lookup(state, None, &cache, settings.deadline_seconds, tasks),
        rows: store.map(|stores| serving_end_users(state, stores, tasks)),
        users: serving_users(state, store, &cache, tasks)?,
        deadline_seconds: settings.deadline_seconds,
        max_end_user_budget_id: state.end_user_identity.max_end_user_budget_id.clone(),
        cache,
    };
    if let Some(stores) = store {
        let org = serving_store!(DatabaseOrgStore, state, stores, settings, tasks);
        Arc::get_mut(&mut parts.org)?.store = Some(org);
    }
    Some(central_ports(&parts))
}

pub(crate) fn serving_users(
    state: &ServerState,
    store: Option<&RoutedStores>,
    cache: &Arc<GatewayCache>,
    tasks: &TaskTracker,
) -> Option<Arc<UserLookup>> {
    let settings = &state.end_user_identity.validation.settings;
    let mut users = user_lookup(None, cache, settings, tasks)?;
    if let Some(stores) = store {
        Arc::get_mut(&mut users)?.store = Some(serving_store!(
            DatabaseUserStore,
            state,
            stores,
            settings,
            tasks
        ));
    }
    Some(users)
}

pub(crate) fn serving_end_users(
    state: &ServerState,
    stores: &RoutedStores,
    tasks: &TaskTracker,
) -> Arc<DatabaseEndUsers> {
    let settings = &state.end_user_identity.validation.settings;
    Arc::new(DatabaseEndUsers {
        writer: Arc::clone(&stores.writer),
        reader: Arc::clone(&stores.reader),
        availability: Arc::clone(&stores.availability),
        default_deadline_seconds: settings.deadline_seconds,
        tracker: Arc::clone(&state.lookup_stalls),
        tasks: tasks.clone(),
    })
}

fn central_ports(parts: &BuildParts<'_>) -> CentralPorts {
    let defaults = Arc::new(DefaultBudgets {
        rows: parts.rows.clone(),
        cache: Arc::clone(&parts.cache),
        max_end_user_budget_id: parts.max_end_user_budget_id.clone(),
    });
    let member_defaults: Arc<dyn DefaultBudgetSource> = Arc::<DefaultBudgets>::clone(&defaults);
    let collaborators = check_collaborators(parts, member_defaults);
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
        reservation_counters: Arc::new(ReservationCounters {
            cache: Arc::<GatewayCache>::clone(&parts.cache),
            tags: Arc::clone(&collaborators.tags),
            groups: Arc::clone(&collaborators.groups),
            durations: OwnedDurations {
                zones: TimeZoneDatabase::from_env(),
            },
            database: parts.store.is_some(),
        }),
        collaborators,
    }
}

fn check_collaborators(
    parts: &BuildParts<'_>,
    defaults: Arc<dyn DefaultBudgetSource>,
) -> Arc<CheckCollaborators> {
    let memberships = parts.store.map(|stores| {
        memberships::lookup(
            &parts.cache,
            stores,
            parts.deadline_seconds,
            &parts.state.lookup_stalls,
            parts.tasks,
        )
    });
    collaborators::build(collaborators::Parts {
        state: parts.state,
        slot: parts.slot,
        stores: parts.store,
        cache: Arc::<GatewayCache>::clone(&parts.cache),
        team_lookup: Arc::clone(&parts.team_lookup),
        org: Arc::clone(&parts.org),
        users: Arc::clone(&parts.users),
        memberships,
        defaults,
        deadline_seconds: parts.deadline_seconds,
        tasks: parts.tasks,
    })
}

fn fetches(parts: &BuildParts<'_>) -> Arc<dyn CentralFetches> {
    let global_spend = parts.store.and_then(|stores| global_spend(parts, stores));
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
            stores: parts.store.cloned(),
            max_end_user_budget_id: parts.max_end_user_budget_id.clone(),
        },
        global_spend,
        max_budget: parts.state.auth_model_budgets.settings.max_budget,
    })
}

pub(crate) fn serving_permissions(
    state: &ServerState,
    stores: &RoutedStores,
    tasks: &TaskTracker,
    use_writer: bool,
) -> Arc<dyn ObjectPermissionStore> {
    let settings = &state.end_user_identity.validation.settings;
    let mut permissions = permission_store(stores, settings, tasks, use_writer);
    permissions.context.tracker = Arc::clone(&state.lookup_stalls);
    Arc::new(permissions)
}

fn team_lookup(
    state: &Arc<ServerState>,
    store: Option<&RoutedStores>,
    cache: &Arc<GatewayCache>,
    settings: &ResolverSettings,
    tasks: &TaskTracker,
) -> Option<Arc<TeamLookup>> {
    let invalidation = invalidation_writer(state, cache)?;
    let team_cache: Arc<dyn TeamCache> = Arc::new(GatewayTeamCache {
        cache: Arc::clone(cache),
        invalidation,
    });
    let database = store.map(|stores| TeamDatabase {
        store: serving_store!(DatabaseTeamStore, state, stores, settings, tasks),
        permission_reader: serving_permissions(state, stores, tasks, false),
        permission_writer: serving_permissions(state, stores, tasks, true),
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

fn global_spend(parts: &BuildParts<'_>, stores: &RoutedStores) -> Option<GlobalSpendFetcher> {
    let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?;
    Some(GlobalSpendFetcher {
        rows: Arc::new(ProxyBudget(stores.clone())),
        cache: Arc::new(MemoryCache { operations: memory }),
        coordinator: EventDrivenCacheCoordinator::new(
            GLOBAL_SPEND_COORDINATOR.to_owned(),
            Duration::from_secs(GLOBAL_SPEND_WAIT_SECONDS),
        ),
        tracker: Arc::clone(&parts.state.lookup_stalls),
        tasks: parts.tasks.clone(),
        default_deadline_seconds: parts.deadline_seconds,
        alerts: Arc::new(BudgetAlerts {
            alerts: Arc::clone(&parts.slot.alerts),
            tasks: parts.tasks.clone(),
        }),
    })
}

pub(crate) const fn tracker() -> DbLookupStallTracker<SystemClock> {
    DbLookupStallTracker {
        clock: SystemClock,
        last_hit: Mutex::new(None),
    }
}
