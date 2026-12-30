use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Request, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use serde::Deserialize as _;
use tokio::sync::Mutex;
use tower::ServiceExt as _;

use super::config::read_field;
use crate::app::pass_through::PATHS;
use crate::auth_context::AuthContext;
use crate::config_fields::error::ConfigFieldError;
use crate::config_fields::ports::{ConfigFieldCaller, ConfigFieldServices};
use crate::config_fields::records::{ConfigFieldUpdate as RowFieldUpdate, ConfigType};
use crate::config_fields::write::update_config_general_settings;
use crate::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use crate::endpoints::passthrough_config_writes::routes::{
    PassThroughWriteState, routes as writes,
};
use crate::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldInfo, ConfigFieldUpdate, GeneralSettingsError, GeneralSettingsStore,
    internal_failure,
};
use crate::passthrough::route_registration::SharedPassThroughRoutes;
use crate::proxy_config_state::snapshot::ConfigWithBaseline;
use crate::shared_ports::settings::ProxySettingsStore;

// get_config_general_settings and update_config_general_settings with the caller LiteLLM hands them as user_api_key_dict
pub struct CallerSettings {
    pub settings: Arc<ProxySettingsStore>,
    pub caller: ConfigFieldCaller,
    // writes publish their lists in the order they stored their rows
    pub order: Arc<Mutex<()>>,
}

impl GeneralSettingsStore for CallerSettings {
    async fn get_field(&self, name: &str) -> Result<ConfigFieldInfo, GeneralSettingsError> {
        let row = read_field(&self.settings, &self.caller, name).await?;
        let field_value =
            JsonData::deserialize(row.field_value).map_err(|_undecodable| internal_failure())?;
        Ok(ConfigFieldInfo {
            field_name: row.field_name,
            field_value,
        })
    }

    // the overlay worker locks the live config to publish, so the list waits until this write drops its guard
    async fn update_field(&self, update: ConfigFieldUpdate) -> Result<(), GeneralSettingsError> {
        let row = RowFieldUpdate {
            field_name: update.field_name,
            field_value: serde_json::to_value(update.field_value)
                .map_err(|_invalid| internal_failure())?,
            config_type: ConfigType::GeneralSettings,
        };
        let order = self.order.lock().await;
        let deferred = DeferredOverlay::default();
        let store = &self.settings.state;
        let mut config = store.config.lock().await;
        let services = ConfigFieldServices {
            state: &mut config,
            database: store.database.as_ref(),
            runtime: store.runtime.as_ref(),
            plugins: store.plugins.as_ref(),
            audit: store.audit.as_ref(),
            overlay: &deferred,
        };
        let written = Box::pin(update_config_general_settings(services, &self.caller, &row)).await;
        drop(config);
        written.map(drop)?;
        if let Some(list) = deferred.published.into_inner() {
            let served = self
                .settings
                .overlay
                .serve_pass_through_endpoints(&list)
                .await;
            served.map_err(ConfigFieldError::from)?;
        }
        drop(order);
        Ok(())
    }
}

// the list update_config_general_settings re-serves, held until the live config guard drops
#[derive(Default)]
pub struct DeferredOverlay {
    pub published: Mutex<Option<Vec<JsonValue>>>,
}

#[async_trait]
impl ConfigOverlayPort for DeferredOverlay {
    // the pass-through writes edit a resource list, never a UI field that reloads the config
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        Err(ConfigOverlayPortError::Reload)
    }

    async fn serve_pass_through_endpoints(
        &self,
        db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        *self.published.lock().await = Some(db_endpoints.to_vec());
        Ok(())
    }
}

// what every write request shares; each request adds its own caller
pub struct WriteBase {
    pub settings: Arc<ProxySettingsStore>,
    pub order: Arc<Mutex<()>>,
    pub routes: SharedPassThroughRoutes,
    pub secrets: Arc<SecretLookup>,
    pub environment: Arc<BTreeMap<String, String>>,
}

// B8520's three writes, each served by a store bound to the caller key auth resolved
pub fn routes(base: WriteBase) -> Router {
    let [endpoints, endpoint, _team] = PATHS;
    Router::new()
        .route(endpoints, post(caller_writes).delete(caller_writes))
        .route(endpoint, post(caller_writes))
        .with_state(Arc::new(base))
}

async fn caller_writes(State(base): State<Arc<WriteBase>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let context = parts.extensions.get::<AuthContext>().cloned();
    let caller = match context
        .as_ref()
        .map(|found| ConfigFieldCaller::from_principal(&found.principal))
    {
        Some(Ok(resolved)) => resolved,
        Some(Err(_unreadable)) => return ConfigFieldError::Internal.into_response(),
        // B8520's require_caller answers 401 before the store is asked
        None => ConfigFieldCaller {
            user_id: None,
            user_role: None,
            api_key: None,
        },
    };
    // this router's path params would double the inner router's, so the inner request carries only the caller
    let mut inner = Request::new(body);
    *inner.method_mut() = parts.method;
    *inner.uri_mut() = parts.uri;
    *inner.version_mut() = parts.version;
    *inner.headers_mut() = parts.headers;
    if let Some(found) = context {
        inner.extensions_mut().insert(found);
    }
    let state = PassThroughWriteState {
        settings: Arc::new(CallerSettings {
            settings: Arc::clone(&base.settings),
            caller,
            order: Arc::clone(&base.order),
        }),
        routes: Arc::clone(&base.routes),
        secrets: Arc::clone(&base.secrets),
        environment: Arc::clone(&base.environment),
    };
    let Ok(response) = writes(state).oneshot(inner).await;
    response
}
