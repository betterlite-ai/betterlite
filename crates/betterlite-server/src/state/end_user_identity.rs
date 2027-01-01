use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_auth::auth_end_users::postgres::DatabaseEndUsers;
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::{UserDefaultsSource, UserLookup};
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, NoDefaultTeams, PortError};
use betterlite_auth::auth_user_lookup::store::{DatabaseUserStore, UserStore};
use betterlite_auth::end_user_identity::existence::EndUserObjectExistence;
use betterlite_auth::end_user_identity::resolve::{DatabaseLookups, EndUserIdResolver};
use betterlite_auth::end_user_registry::EndUserRegistry;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::auth_cache::Settings as CacheSettings;
use betterlite_config::sections::end_user_registry::Settings as RegistrySettings;
use betterlite_config::sections::request_headers::Settings;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::database_failures::gate::DbLookupStallTracker;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use tokio_util::task::TaskTracker;

use crate::state::ServerState;
use crate::state::auth_resource_grants;
use crate::state::central_auth_checks::build::tracker;
use crate::state::creation_defaults::CreationDefaults;
use crate::state::health::lookup::{NoFallback, TrackedValidation};
use crate::state::shared::{Shared, routed_stores};

// betterlite-cache's MEMORY_MAX_SIZE_PER_ITEM_KIB, which is crate-private there
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;
// B736 keeps the user read throttle at DEFAULT_IN_MEMORY_TTL's 5-second default
const DB_CACHE_EXPIRY: i64 = 5;
// last_db_access_time's LimitedSizeOrderedDict bound
const CADENCE_MAX_SIZE: usize = 100;

type ProductionExistence = EndUserObjectExistence<
    DatabaseEndUsers,
    DatabaseEndUsers,
    AuthCache<DualCache<LocalMemoryOps>>,
>;

// what the production resolver needs from config beyond the two registry flags the slot exposes
pub(crate) struct ResolverSettings {
    pub(crate) registry: RegistrySettings,
    pub(crate) cache: CacheSettings,
    pub(crate) deadline_seconds: f64,
    pub(crate) lookup_stalls: Arc<DbLookupStallTracker>,
    // the user defaults a created user starts with, read per create since a stored litellm_settings row sets them
    pub(crate) defaults: Arc<CreationDefaults>,
}

impl ResolverSettings {
    pub(crate) fn reads(&self, tasks: &TaskTracker) -> ReadContext {
        ReadContext {
            default_deadline_seconds: self.deadline_seconds,
            tracker: Arc::clone(&self.lookup_stalls),
            tasks: tasks.clone(),
        }
    }

    // the one read of these four settings; every user and team lookup builder starts from it
    #[must_use]
    pub(crate) fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            registry: config.sections.end_user_registry.clone(),
            cache: config.sections.auth_cache,
            deadline_seconds: config.sections.database_failures.deadline_seconds,
            lookup_stalls: Arc::clone(&shared.lookup_stalls),
            defaults: Arc::new(CreationDefaults::new(config, shared)),
        }
    }
}

enum Installed {
    Unbuilt,
    Failed,
    Ready(Arc<EndUserIdResolver>),
}

// the resolver and the settings it is built from, kept out of the slot's public flags
pub struct Validation {
    installed: Mutex<Installed>,
    pub(crate) settings: ResolverSettings,
}

// B10050's extraction settings, the B1218 validation flag and the resolver the proxy builds from them
pub struct Slot {
    pub database: bool,
    pub validate_end_user_id_in_db: bool,
    pub max_end_user_budget_id: Option<String>,
    pub request_headers: Settings,
    pub validation: Validation,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let database = auth_resource_grants::Slot::new(config, shared).database;
        let validation = Validation {
            installed: Mutex::new(Installed::Unbuilt),
            settings: ResolverSettings::new(config, shared),
        };
        let registry = &validation.settings.registry;
        Self {
            database,
            validate_end_user_id_in_db: registry.validate_end_user_id_in_db,
            max_end_user_budget_id: registry.max_end_user_budget_id.clone(),
            request_headers: config.sections.request_headers.clone(),
            validation,
        }
    }

    // the first request that needs validation builds the resolver once, and every later request shares it
    #[must_use]
    pub fn resolver(
        &self,
        state: &Arc<ServerState>,
        tasks: &TaskTracker,
    ) -> Option<Arc<EndUserIdResolver>> {
        if !self.database || !self.validate_end_user_id_in_db {
            return None;
        }
        let mut installed = self
            .validation
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(&*installed, Installed::Unbuilt) {
            *installed =
                build_resolver(state, self, tasks).map_or(Installed::Failed, Installed::Ready);
        }
        match &*installed {
            Installed::Ready(resolver) => Some(Arc::clone(resolver)),
            Installed::Failed | Installed::Unbuilt => None,
        }
    }
}

// The production resolver: B733's cache, B739's row lookup, B736's user probe and B1218's registry.
fn build_resolver(
    state: &Arc<ServerState>,
    slot: &Slot,
    tasks: &TaskTracker,
) -> Option<Arc<EndUserIdResolver>> {
    let stores = routed_stores(state)?;
    let settings = &slot.validation.settings;
    let cache = production_cache(&settings.cache)?;
    let end_users = end_user_rows(&stores, settings.reads(tasks));
    let existence = ProductionExistence {
        rows: Some(Arc::<DatabaseEndUsers>::clone(&end_users)),
        budgets: Some(end_users),
        cache: Arc::clone(&cache),
        registry: Arc::new(EndUserRegistry::new(settings.registry.clone())),
        store: stores.writer.as_ref().clone(),
        max_end_user_budget_id: slot.max_end_user_budget_id.clone(),
    };
    let probe = TrackedValidation {
        end_users: Arc::new(existence),
        users: user_lookup(Some(&stores), &cache, settings, tasks)?,
        reads: settings.reads(tasks),
    };
    Some(Arc::new(EndUserIdResolver {
        validate_end_user_id_in_db: slot.validate_end_user_id_in_db,
        max_end_user_budget_id: slot.max_end_user_budget_id.clone(),
        lookups: Some(DatabaseLookups {
            end_users: Arc::new(probe),
            users: Arc::new(NoFallback),
            // The tracked probe owns the validation deadline, including the fallback.
            deadline_seconds: f64::INFINITY,
        }),
        cache,
    }))
}

#[must_use]
pub fn production_end_users(
    stores: &RoutedStores,
    deadline_seconds: f64,
    tasks: &TaskTracker,
) -> Arc<DatabaseEndUsers> {
    end_user_rows(
        stores,
        ReadContext {
            default_deadline_seconds: deadline_seconds,
            tracker: Arc::new(tracker()),
            tasks: tasks.clone(),
        },
    )
}

pub(crate) fn end_user_rows(stores: &RoutedStores, reads: ReadContext) -> Arc<DatabaseEndUsers> {
    Arc::new(DatabaseEndUsers {
        writer: Arc::clone(&stores.writer),
        reader: Arc::clone(&stores.reader),
        availability: Arc::clone(&stores.availability),
        default_deadline_seconds: reads.default_deadline_seconds,
        tracker: reads.tracker,
        tasks: reads.tasks,
    })
}

pub(crate) fn production_cache(
    settings: &CacheSettings,
) -> Option<Arc<AuthCache<DualCache<LocalMemoryOps>>>> {
    let clock = wall_clock();
    let ordinary = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, Arc::clone(&clock)).ok()?;
    let key_objects = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, clock).ok()?;
    Some(Arc::new(gateway_cache(
        Arc::new(ordinary),
        Arc::new(key_objects),
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(settings.gateway_memory_ttl),
            default_redis_ttl: settings.gateway_redis_ttl,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
        settings.management_object_ttl,
    )))
}

pub(crate) fn user_lookup(
    stores: Option<&RoutedStores>,
    cache: &Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    settings: &ResolverSettings,
    tasks: &TaskTracker,
) -> Option<Arc<UserLookup>> {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).ok()?;
    let lookup_cache = Arc::<AuthCache<DualCache<LocalMemoryOps>>>::clone(cache);
    let defaults: Arc<dyn UserDefaultsSource> = Arc::<CreationDefaults>::clone(&settings.defaults);
    Some(Arc::new(UserLookup {
        cache: lookup_cache,
        store: stores.map(|routed| -> Arc<dyn UserStore> {
            Arc::new(DatabaseUserStore {
                reader: routed.reader.as_ref().clone(),
                writer: routed.writer.as_ref().clone(),
                availability: Arc::clone(&routed.availability),
                default_deadline_seconds: settings.deadline_seconds,
                tracker: Arc::clone(&settings.lookup_stalls),
                tasks: tasks.clone(),
            })
        }),
        cadence: Arc::new(Cadence::new(CADENCE_MAX_SIZE, Arc::new(WallClock))),
        db_cache_expiry: DB_CACHE_EXPIRY,
        budget_reset: Arc::new(UnwiredBudgetReset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: tasks.clone(),
        defaults: Some(defaults),
        redactor: Arc::new(redactor),
    }))
}

// the memory tiers expire by wall time, and every verdict write carries its own 300- or 60-second ttl
pub(crate) fn wall_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}

// B2317 owns get_budget_reset_time, and the existence probe never creates a user, so this port refuses
struct UnwiredBudgetReset;

impl BudgetResetCalculator for UnwiredBudgetReset {
    fn reset_time(&self, _budget_duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new("the budget reset time is not wired yet"))
    }
}
