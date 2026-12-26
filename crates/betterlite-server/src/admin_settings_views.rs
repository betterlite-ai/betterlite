pub mod alerting;
pub mod denial;
pub mod error;
pub mod ports;
pub mod providers;
pub mod records;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::Extension;
use axum::routing::get;

use self::error::AdminSettingsError;
use self::ports::AlertingArgsSource;
use crate::auth::auth_identity::AuthContext;
use crate::config_fields::ports::ConfigFieldRows;
use crate::proxy_config_state::state::ProxyConfigState;

// user_api_key_dict for these routes: optional because FastAPI's auth dependency answers 401 when it is missing
pub(crate) type Auth = Option<Extension<AuthContext>>;

pub const MODEL_SETTINGS_PATH: &str = "/model/settings";
pub const ALERTING_SETTINGS_PATH: &str = "/alerting/settings";

// what B8675 builds once per mount: B8380's live config state, the config rows behind shared.db and B8399's live alerting arguments
#[derive(Clone)]
pub struct AdminSettingsState {
    pub config: Arc<ProxyConfigState>,
    pub database: Option<Arc<dyn ConfigFieldRows>>,
    pub alerting: Arc<dyn AlertingArgsSource>,
}

// GET /model/settings and GET /alerting/settings; B8675 mounts them inside the proxy's auth layers
pub fn routes(state: AdminSettingsState) -> Router {
    Router::new()
        .route(MODEL_SETTINGS_PATH, get(providers::model_settings))
        .route(ALERTING_SETTINGS_PATH, get(alerting::alerting_settings))
        .with_state(state)
}

// the caller both routes require before they answer anything
fn caller(auth: Auth) -> Result<AuthContext, AdminSettingsError> {
    match auth {
        Some(Extension(context)) => Ok(context),
        None => Err(AdminSettingsError::Unauthenticated),
    }
}
