use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::store::DatabaseUserStore;
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::key_info::access_support::{empty_team_lookup, team_lookup};
use betterlite_server_management::key_limit_policy::reads::PostgresKeyLimitReads;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_policy_fields::hooks::KeyHooks;
use betterlite_server_management::python_hooks::HooksError;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::python_hooks::slots::{HookSlot, LoadedHook};
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use betterlite_server_management::team_logging_controls::access::team_access;
use jiff::tz::TimeZoneDatabase;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

use super::support::NoOrgCache;

// The collaborators one /key/update request reads, resolved once when the router is built.
pub(super) struct UpdateState {
    pub(super) server: Arc<ServerState>,
    pub(super) database: Option<Arc<PostgresStore>>,
    pub(super) teams: TeamLookup,
    pub(super) access: Arc<TeamAccess>,
    pub(super) general: GeneralSettingsMap,
    pub(super) zones: TimeZoneDatabase,
    python: PythonHooks,
    hooks: AsyncMutex<Option<Arc<LoadedHooks>>>,
}

pub(super) struct LoadedHooks {
    pub(super) hooks: KeyHooks,
    // a configured hook that could not be imported fails every update closed instead of skipping the check
    pub(super) error: Option<CaughtFailure>,
}

#[cfg_attr(test, mutants::skip)]
impl UpdateState {
    pub(super) fn build(state: &Arc<ServerState>) -> Self {
        let database = cli_writer_store(state);
        let deadline = state.config.sections.database_failures.deadline_seconds;
        let teams = database.as_deref().map_or_else(empty_team_lookup, |store| {
            team_lookup(store, deadline, TaskTracker::new())
        });
        let access = Arc::new(team_access(
            state.auth_key_validation.user_lookup(state, None),
        ));
        let mut entries = BTreeMap::new();
        if let Some(value) = state
            .config
            .sections
            .team_admin_fields
            .editable_team_fields
            .as_ref()
        {
            entries.insert(EDITABLE_FIELDS_SETTING.to_owned(), value.clone());
        }
        Self {
            server: Arc::clone(state),
            database,
            teams,
            access,
            general: GeneralSettingsMap { entries },
            zones: TimeZoneDatabase::from_env(),
            python: PythonHooks::new(config_file_path()),
            hooks: AsyncMutex::new(None),
        }
    }

    pub(super) async fn loaded_hooks(&self) -> Arc<LoadedHooks> {
        let mut cell = self.hooks.lock().await;
        if let Some(loaded) = cell.as_ref() {
            return Arc::clone(loaded);
        }
        let loaded = Arc::new(load_hooks(self.server.as_ref(), &self.python).await);
        *cell = Some(Arc::clone(&loaded));
        loaded
    }
}

// Hooks resolve on the first update and are kept, so a broken module fails the request, not the boot.
#[cfg_attr(test, mutants::skip)]
async fn load_hooks(state: &ServerState, python: &PythonHooks) -> LoadedHooks {
    let settings = &state.config.sections.key_policy_fields;
    let update = load_slot(
        python,
        HookSlot::CustomKeyUpdate,
        settings.update_hook.as_deref(),
    )
    .await;
    let policy = load_slot(
        python,
        HookSlot::CustomKeyPolicy,
        settings.policy_hook.as_deref(),
    )
    .await;
    match (update, policy) {
        (Ok(update), Ok(policy)) => LoadedHooks {
            hooks: KeyHooks {
                generate: None,
                update,
                policy,
            },
            error: None,
        },
        (Err(error), _) | (_, Err(error)) => LoadedHooks {
            hooks: KeyHooks::default(),
            error: Some(error),
        },
    }
}

#[cfg_attr(test, mutants::skip)]
async fn load_slot(
    python: &PythonHooks,
    slot: HookSlot,
    value: Option<&str>,
) -> Result<Option<LoadedHook>, CaughtFailure> {
    let Some(configured) = value else {
        return Ok(None);
    };
    python
        .load_hook(slot, configured)
        .await
        .map(Some)
        .map_err(hook_failure)
}

#[cfg_attr(test, mutants::skip)]
fn hook_failure(error: HooksError) -> CaughtFailure {
    CaughtFailure::Failure {
        class: "Exception",
        message: error.to_string(),
    }
}

// get_org_object and the caller's memberships and key limits, over the writer and an uncached org read.
#[cfg_attr(test, mutants::skip)]
pub(super) fn limit_reads(
    state: &ServerState,
    store: &PostgresStore,
    tasks: &TaskTracker,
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
        cache: Arc::new(NoOrgCache),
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
        now: unix_seconds(),
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn stored_cipher(state: &ServerState) -> StoredCipher<OsNonces, TracingDiagnostics> {
    StoredCipher {
        settings: state.config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

// No MCP server catalog is composed into this state yet, so the grants check reads an empty registry.
#[cfg_attr(test, mutants::skip)]
pub(super) fn empty_registry() -> SharedRegistry {
    Arc::new(tokio::sync::RwLock::new(ServerRegistry::new(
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
fn unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}

// the proxy's own --config argument, which the Python hooks resolve modules relative to
#[cfg_attr(test, mutants::skip)]
fn config_file_path() -> Option<PathBuf> {
    let mut arguments = std::env::args_os().skip(1);
    while let Some(argument) = arguments.next() {
        let Some(text) = argument.to_str() else {
            continue;
        };
        if text == "--config" {
            return arguments.next().map(PathBuf::from);
        }
        if let Some(value) = text.strip_prefix("--config=") {
            return Some(PathBuf::from(value));
        }
    }
    None
}
