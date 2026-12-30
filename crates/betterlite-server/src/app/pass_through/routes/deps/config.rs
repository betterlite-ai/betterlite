use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_redact::setting_redaction::redact_setting_value;
use serde::Deserialize as _;
use tokio::time::timeout;

use super::publication::publish;
use super::writes::{Writer, routes as writes};
use crate::config_fields::records::GENERAL_SETTINGS;
use crate::endpoints::passthrough_config_reads::caller::CallerAccess;
use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::endpoints::passthrough_config_reads::ports::{
    ConfigEndpointsSource, GeneralSettingsReader, SettingsReadError, TeamLookup,
};
use crate::endpoints::passthrough_config_reads::route::{PassThroughConfigState, routes as reads};
use crate::endpoints::passthrough_config_reads::team_lookup::DatabaseTeamLookup;
use crate::proxy_config_state::state::ProxyConfigState;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

#[async_trait]
impl GeneralSettingsReader for Writer {
    async fn general_setting(
        &self,
        name: &str,
        access: CallerAccess,
    ) -> Result<Option<JsonData>, SettingsReadError> {
        if access == CallerAccess::Limited {
            return Err(SettingsReadError::NotAllowed);
        }
        let snapshot = timeout(self.database_wait, self.read())
            .await
            .map_err(|_elapsed| SettingsReadError::Unavailable)?
            .map_err(|_failure| SettingsReadError::Unavailable)?;
        if let Err(error) = publish(self, &snapshot).await {
            tracing::error!(%error, "the stored pass-through routes could not be restored");
        }
        let value =
            redact_setting_value(name, &snapshot.endpoints, access == CallerAccess::FullAdmin);
        JsonData::deserialize(value)
            .map(Some)
            .map_err(|_invalid| SettingsReadError::Unavailable)
    }
}

pub struct FileEndpoints {
    pub entries: Vec<JsonData>,
}

impl ConfigEndpointsSource for FileEndpoints {
    fn configured_endpoints(&self) -> Option<&[JsonData]> {
        Some(&self.entries)
    }
}

pub struct NoTeams;

#[async_trait]
impl TeamLookup for NoTeams {
    async fn find_team_metadata(&self, _team_id: &str) -> Result<Option<JsonData>, TeamQueryError> {
        Ok(None)
    }
}

#[must_use]
pub fn file_endpoints(config: &ProxyConfigState) -> Vec<JsonData> {
    let declared = config
        .snapshot
        .get(GENERAL_SETTINGS)
        .and_then(|general| general.get(PASS_THROUGH_FIELD));
    let Some(listed) = declared else {
        return Vec::new();
    };
    Option::<Vec<JsonData>>::deserialize(listed)
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "the config file's pass_through_endpoints is not a list, so the read lists none of it");
            None
        })
        .unwrap_or_default()
}

pub fn routes(state: &Arc<ServerState>) -> Router {
    let shared = &state.shared;
    let writer = Arc::new(Writer::new(Arc::clone(state)));
    let config_endpoints: Arc<dyn ConfigEndpointsSource> = Arc::new(FileEndpoints {
        entries: file_endpoints(&shared.proxy_config),
    });
    let read = match routed_stores(state) {
        None => PassThroughConfigState {
            settings: None,
            config_endpoints,
            teams: Arc::new(NoTeams),
        },
        Some(stores) => PassThroughConfigState {
            settings: Some(Arc::<Writer>::clone(&writer)),
            config_endpoints,
            teams: Arc::new(DatabaseTeamLookup { stores }),
        },
    };
    reads(read).merge(writes(writer))
}
