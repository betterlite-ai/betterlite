use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use axum::Router;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use serde::Deserialize as _;
use tokio::sync::{Mutex, Semaphore};

use super::writes::{AUDIT_SLOTS, WriteBase, Writer, routes as writes};
use crate::config_fields::error::ConfigFieldError;
use crate::config_fields::ports::{
    ConfigFieldCaller, ConfigFieldServices, PROXY_ADMIN_ROLE, PROXY_ADMIN_VIEWER_ROLE,
};
use crate::config_fields::read::get_config_general_settings;
use crate::config_fields::records::ConfigFieldInfo as RowFieldInfo;
use crate::endpoints::passthrough_config_reads::caller::CallerAccess;
use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::endpoints::passthrough_config_reads::ports::{
    ConfigEndpointsSource, GeneralSettingsReader, SettingsReadError, TeamLookup,
};
use crate::endpoints::passthrough_config_reads::route::{PassThroughConfigState, routes as reads};
use crate::endpoints::passthrough_config_reads::team_lookup::DatabaseTeamLookup;
use crate::proxy_config_state::state::ProxyConfigState;
use crate::shared_ports::settings::ProxySettingsStore;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

const GENERAL_SETTINGS: &str = "general_settings";

pub struct RoleSettings {
    pub settings: Arc<ProxySettingsStore>,
}

#[async_trait]
impl GeneralSettingsReader for RoleSettings {
    async fn general_setting(
        &self,
        name: &str,
        access: CallerAccess,
    ) -> Result<Option<JsonData>, SettingsReadError> {
        let role = match access {
            CallerAccess::FullAdmin => PROXY_ADMIN_ROLE,
            CallerAccess::AdminView => PROXY_ADMIN_VIEWER_ROLE,
            CallerAccess::Limited => return Err(SettingsReadError::NotAllowed),
        };
        let caller = ConfigFieldCaller {
            user_id: None,
            user_role: Some(role.to_owned()),
            api_key: None,
        };
        let read = read_field(&self.settings, &caller, name).await;
        let info = read.map_err(|_refused| SettingsReadError::Unavailable)?;
        JsonData::deserialize(info.field_value)
            .map(Some)
            .map_err(|_undecodable| SettingsReadError::Unavailable)
    }
}

pub async fn read_field(
    settings: &ProxySettingsStore,
    caller: &ConfigFieldCaller,
    name: &str,
) -> Result<RowFieldInfo, ConfigFieldError> {
    let store = &settings.state;
    let mut copy = store.config.settings_snapshot().await;
    let services = ConfigFieldServices {
        state: &mut copy,
        database: store.database.as_ref(),
        runtime: store.runtime.as_ref(),
        plugins: store.plugins.as_ref(),
        audit: store.audit.as_ref(),
        overlay: settings.overlay.as_ref(),
    };
    Box::pin(get_config_general_settings(services, caller, name)).await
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
    let tasks = shared
        .audit
        .tasks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let written = WriteBase {
        writer: Arc::new(Writer {
            settings: Arc::clone(&shared.general_settings),
            order: Arc::new(Mutex::new(())),
            tasks,
            audits: Arc::new(Semaphore::new(AUDIT_SLOTS)),
        }),
        routes: Arc::clone(&shared.config_sync.pass_through.routes),
        secrets: Arc::clone(&shared.secrets),
        environment: Arc::new(shared.environment.clone()),
    };
    reads(read_state(state)).merge(writes(written))
}

fn read_state(state: &Arc<ServerState>) -> PassThroughConfigState {
    let shared = &state.shared;
    let config_endpoints: Arc<dyn ConfigEndpointsSource> = Arc::new(FileEndpoints {
        entries: file_endpoints(&shared.proxy_config),
    });
    let Some(stores) = routed_stores(state) else {
        return PassThroughConfigState {
            settings: None,
            config_endpoints,
            teams: Arc::new(NoTeams),
        };
    };
    let settings: Arc<dyn GeneralSettingsReader> = Arc::new(RoleSettings {
        settings: Arc::clone(&shared.general_settings),
    });
    PassThroughConfigState {
        settings: Some(settings),
        config_endpoints,
        teams: Arc::new(DatabaseTeamLookup { stores }),
    }
}
