use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::store::DatabaseUserStore;
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::key_info::access_support::{empty_team_lookup, team_lookup};
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_policy_fields::hooks::KeyHooks;
use betterlite_server_management::python_hooks::HooksError;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::python_hooks::slots::{HookSlot, LoadedHook};
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use betterlite_server_management::team_logging_controls::access::team_access;
use jiff::tz::TimeZoneDatabase;
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;

use super::events::{self, UpdatedEventDispatch};
use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

pub(super) struct UpdateState {
    pub(super) server: Arc<ServerState>,
    pub(super) database: Option<Arc<PostgresStore>>,
    pub(super) teams: TeamLookup,
    pub(super) access: Arc<TeamAccess>,
    pub(super) general: GeneralSettingsMap,
    pub(super) zones: TimeZoneDatabase,
    pub(super) event_dispatch: Option<Arc<UpdatedEventDispatch>>,
    python: Arc<PythonHooks>,
    hooks: OnceCell<Arc<LoadedHooks>>,
}

pub(super) struct LoadedHooks {
    pub(super) hooks: KeyHooks,
    pub(super) error: Option<CaughtFailure>,
}

#[cfg_attr(test, mutants::skip)]
impl UpdateState {
    pub(super) fn build(state: &Arc<ServerState>, python: &Arc<PythonHooks>) -> Self {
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
        let event_dispatch = database
            .as_deref()
            .map(|store| Arc::new(events::configured(state, store)));
        Self {
            server: Arc::clone(state),
            database,
            teams,
            access,
            general: GeneralSettingsMap { entries },
            zones: TimeZoneDatabase::from_env(),
            event_dispatch,
            python: Arc::clone(python),
            hooks: OnceCell::new(),
        }
    }

    pub(super) async fn loaded_hooks(&self) -> Arc<LoadedHooks> {
        Arc::clone(
            self.hooks
                .get_or_init(|| async {
                    Arc::new(load_hooks(self.server.as_ref(), &self.python).await)
                })
                .await,
        )
    }
}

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
