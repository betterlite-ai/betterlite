use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::{GatewayOrgCache, OrgCache};
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::auth_user_lookup::store::DatabaseUserStore;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_management::key_rotation_write::service::{RotationSettings, RotationTime};
use betterlite_server_management::key_rotation_write::token::SystemRandom;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::key_limit_policy::reads::PostgresKeyLimitReads;
use crate::state::ServerState;

// betterlite-cache's MEMORY_MAX_SIZE_PER_ITEM_KIB, which is crate-private there
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

pub(crate) type KeyCache = AuthCache<DualCache<LocalMemoryOps>>;

// The writer pool, the gateway cache and the MCP registry one regeneration reads, shared by both route spellings and the job.
pub(crate) struct Collaborators {
    pub(crate) server: Arc<ServerState>,
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) cache: Arc<KeyCache>,
    pub(crate) invalidation: AuthInvalidation,
    pub(crate) registry: SharedRegistry,
}

pub(crate) struct RouteState {
    pub(crate) collabs: Collaborators,
    pub(crate) scheduler: Scheduler,
}

// The tracker and cancellation token that keep the rotation job alive as long as the router is mounted.
pub(crate) struct Scheduler {
    pub(crate) tasks: TaskTracker,
    pub(crate) shutdown: CancellationToken,
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn build(state: &Arc<ServerState>) -> Option<RouteState> {
    Some(RouteState {
        collabs: collaborators(state, cli_writer_store(state))?,
        scheduler: Scheduler {
            tasks: TaskTracker::new(),
            shutdown: CancellationToken::new(),
        },
    })
}

// The scheduled job keeps the writer pool it already holds, so the pool is an input here.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn collaborators(
    state: &Arc<ServerState>,
    database: Option<Arc<PostgresStore>>,
) -> Option<Collaborators> {
    let settings = state.config.sections.auth_cache;
    let clock = wall_clock();
    let dual = DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    let cache = Arc::new(gateway_cache(
        Arc::new(LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, Arc::clone(&clock)).ok()?),
        Arc::new(LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, clock).ok()?),
        None,
        dual,
        settings.management_object_ttl,
    ));
    let invalidation = AuthInvalidation {
        auth: Arc::<KeyCache>::clone(&cache),
        usage: None,
        spend: Arc::new(DualCache::new(
            Arc::new(LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock()).ok()?),
            None,
            dual,
        )),
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: state.config.sections.auth_invalidation.access_group_ttl,
    };
    Some(Collaborators {
        server: Arc::clone(state),
        database,
        cache,
        invalidation,
        registry: empty_registry(),
    })
}

// No MCP server catalog is composed into this state yet, so the grants check reads an empty registry.
#[cfg_attr(test, mutants::skip)]
fn empty_registry() -> SharedRegistry {
    Arc::new(RwLock::new(ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        Vec::new(),
        Vec::new(),
    )))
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

#[cfg_attr(test, mutants::skip)]
pub(super) fn stored_cipher(state: &ServerState) -> StoredCipher<OsNonces, TracingDiagnostics> {
    StoredCipher {
        settings: state.config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn rotation_settings<'run>(
    state: &'run ServerState,
    randomness: &'run SystemRandom,
) -> RotationSettings<'run> {
    let sections = &state.config.sections;
    RotationSettings {
        config: &sections.key_rotation_write,
        upperbounds: sections
            .key_limit_policy
            .upperbound_key_generate_params
            .as_ref(),
        policy: &sections.key_access,
        randomness,
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn rotation_time<'run>(
    state: &'run ServerState,
    database: &'run TimeZoneDatabase,
) -> RotationTime<'run> {
    RotationTime {
        now: Utc::now(),
        reset: &state.config.sections.budget_reset,
        timezone: None,
        database,
    }
}

// get_org_object and the caller's user and budget limits, over the shared gateway cache.
#[cfg_attr(test, mutants::skip)]
pub(super) fn limit_reads(
    state: &ServerState,
    store: &PostgresStore,
    tasks: &TaskTracker,
    cache: &Arc<KeyCache>,
) -> PostgresKeyLimitReads {
    let deadline = state.config.sections.database_failures.deadline_seconds;
    let availability = Arc::new(Availability::default());
    let tracker = Arc::new(DbLookupStallTracker {
        clock: DatabaseClock,
        last_hit: Mutex::new(None),
    });
    let org_cache: Arc<dyn OrgCache> = Arc::new(GatewayOrgCache {
        cache: Arc::clone(cache),
    });
    let projects = OrgLookup {
        store: Some(Arc::new(DatabaseOrgStore {
            reader: store.clone(),
            writer: store.clone(),
            availability: Arc::clone(&availability),
            default_deadline_seconds: deadline,
            tracker: Arc::clone(&tracker),
            tasks: tasks.clone(),
        })),
        cache: org_cache,
        in_memory_ttl: 0.0,
    };
    let users = Arc::new(DatabaseUserStore {
        reader: store.clone(),
        writer: store.clone(),
        availability,
        default_deadline_seconds: deadline,
        tracker,
        tasks: tasks.clone(),
    });
    PostgresKeyLimitReads {
        store: store.clone(),
        projects,
        users,
        now: timestamp(),
    }
}

#[cfg_attr(test, mutants::skip)]
fn timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}
