use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

mod handler;
mod query;

#[cfg(test)]
mod tests;

pub(crate) use query::TeamInfoQuery;

// The /team/info state: the shared CLI-writer database, its replica flags, and B801's setting view.
pub(crate) struct TeamInfoState {
    pub server: Arc<ServerState>,
    pub store: Option<Arc<PostgresStore>>,
    pub availability: Availability,
    pub general_settings: GeneralSettingsMap,
}

impl TeamInfoState {
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        let store = server
            .managed_batch_store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(|| cli_writer_store(server))
            .clone();
        let mut entries = BTreeMap::new();
        if let Some(value) = server
            .config
            .sections
            .team_admin_fields
            .editable_team_fields
            .as_ref()
        {
            entries.insert(EDITABLE_FIELDS_SETTING.to_owned(), value.clone());
        }
        Self {
            server: Arc::clone(server),
            store,
            availability: Availability::default(),
            general_settings: GeneralSettingsMap { entries },
        }
    }
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/team/info", get(handler::team_info))
        .with_state(Arc::new(TeamInfoState::new(state)))
}
