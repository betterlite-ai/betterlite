use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;

use crate::state::ServerState;
use crate::state::shared::routed_stores;

mod handler;
mod query;

mod tests;

// The /team/info state: the routed database and B801's setting view.
pub(crate) struct TeamInfoState {
    pub server: Arc<ServerState>,
    pub stores: Option<RoutedStores>,
    pub general_settings: GeneralSettingsMap,
}

impl TeamInfoState {
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        let stores = routed_stores(server);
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
            stores,
            general_settings: GeneralSettingsMap { entries },
        }
    }
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/team/info", get(handler::team_info))
        .with_state(Arc::new(TeamInfoState::new(state)))
}
