use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::key_info::access_support::{empty_team_lookup, team_lookup};
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use betterlite_server_management::team_logging_controls::access::team_access;
use jiff::tz::TimeZoneDatabase;
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;

pub(super) use super::hooks::LoadedHooks;
use super::hooks::load_hooks;
use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

pub(super) struct UpdateState {
    pub(super) server: Arc<ServerState>,
    pub(super) database: Option<Arc<PostgresStore>>,
    pub(super) teams: TeamLookup,
    pub(super) access: Arc<TeamAccess>,
    pub(super) general: GeneralSettingsMap,
    pub(super) zones: TimeZoneDatabase,
    hooks: OnceCell<Arc<LoadedHooks>>,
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
            hooks: OnceCell::new(),
        }
    }

    pub(super) async fn loaded_hooks(&self, python: &Arc<PythonHooks>) -> Arc<LoadedHooks> {
        Arc::clone(
            self.hooks
                .get_or_init(|| async { Arc::new(load_hooks(self.server.as_ref(), python).await) })
                .await,
        )
    }
}
