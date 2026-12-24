use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::OrgCache;
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_user_lookup::store::DatabaseUserStore;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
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

use crate::key_limit_policy::reads::PostgresKeyLimitReads;
use crate::routes::key_update::events::{KeyEventDispatch, configured};
use crate::state::ServerState;
use crate::state::auth_key_lookup::{SharedCacheEviction, Slot};

pub(crate) type KeyCache = AuthCache<DualCache<LocalMemoryOps>>;

// The writer pool, the shared gateway cache and the MCP registry one regeneration reads, shared by both route spellings and the job.
pub(crate) struct Collaborators {
    pub(crate) server: Arc<ServerState>,
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) cache: Option<Arc<KeyCache>>,
    pub(crate) invalidation: Option<Arc<AuthInvalidation>>,
    pub(crate) eviction: SharedCacheEviction,
    pub(crate) registry: SharedRegistry,
    pub(in crate::routes) events: Arc<KeyEventDispatch>,
}

// The interval jobs and their event deliveries run on the spend runtime's tracker and stop on its shutdown token; before one is installed a job gets a pair of its own.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn job_tasks(state: &ServerState) -> (TaskTracker, CancellationToken) {
    let slot = state
        .spend_runtime
        .runtime
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let installed = slot.clone();
    drop(slot);
    installed.map_or_else(
        || (TaskTracker::new(), CancellationToken::new()),
        |running| (running.tasks.clone(), running.shutdown_signal.clone()),
    )
}

// The scheduled job keeps the writer pool it already holds, so the pool is an input here.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn collaborators(
    state: &Arc<ServerState>,
    database: Option<Arc<PostgresStore>>,
) -> Collaborators {
    let composition = Slot::composed(&state.auth_key_lookup);
    let invalidation = composition
        .as_ref()
        .map(|composed| Arc::clone(&composed.invalidation));
    Collaborators {
        server: Arc::clone(state),
        database,
        cache: composition.map(|composed| Arc::clone(&composed.cache)),
        eviction: SharedCacheEviction {
            invalidation: invalidation.clone(),
        },
        invalidation,
        registry: empty_registry(),
        events: Arc::new(configured(state)),
    }
}

// No MCP server catalog is composed into this state yet, so the grants check reads an empty registry.
#[cfg_attr(test, mutants::skip)]
pub(in crate::routes) fn empty_registry() -> SharedRegistry {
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

#[cfg_attr(test, mutants::skip)]
pub(in crate::routes) fn stored_cipher(
    state: &ServerState,
) -> StoredCipher<OsNonces, TracingDiagnostics> {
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
pub(in crate::routes) fn limit_reads(
    state: &ServerState,
    store: &PostgresStore,
    tasks: &TaskTracker,
    cache: Arc<dyn OrgCache>,
) -> PostgresKeyLimitReads {
    let deadline = state.config.sections.database_failures.deadline_seconds;
    let availability = Arc::new(Availability::default());
    let tracker = Arc::new(DbLookupStallTracker {
        clock: DatabaseClock,
        last_hit: Mutex::new(None),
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
        cache,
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
