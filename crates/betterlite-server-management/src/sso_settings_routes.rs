pub mod decode;
pub mod error;
pub mod masking;
pub mod models;
pub mod schema;
pub mod state;
pub mod store;

mod handlers;
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::{get, patch};

use self::handlers::{get_sso_settings, update_sso_settings};
use self::state::{ConfigOverlayPort, SsoRouteState, SsoSettingsState};

pub const GET_SSO_SETTINGS_PATH: &str = "/get/sso_settings";
pub const UPDATE_SSO_SETTINGS_PATH: &str = "/update/sso_settings";

// B052's route policy authenticates and authorizes both methods; the handlers add no role check of their own.
pub fn routes(state: SsoSettingsState, overlay: Arc<dyn ConfigOverlayPort>) -> Router {
    let route_state = SsoRouteState {
        settings: state,
        overlay,
    };
    Router::new()
        .route(GET_SSO_SETTINGS_PATH, get(get_sso_settings))
        .route(UPDATE_SSO_SETTINGS_PATH, patch(update_sso_settings))
        .with_state(route_state)
}
