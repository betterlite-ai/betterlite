use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, patch};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;

use super::decode::decode_ui_settings_patch;
use super::error::UiSettingsRouteError;
use super::get::get_response;
use super::patch::{PatchCaller, patch_response};
use super::state::UiSettingsRoutesState;

pub const GET_UI_SETTINGS_PATH: &str = "/get/ui_settings";
pub const UPDATE_UI_SETTINGS_PATH: &str = "/update/ui_settings";

pub struct UiSettingsRouters {
    pub public: Router,
    pub keyed: Router,
}

pub fn routes(state: UiSettingsRoutesState) -> UiSettingsRouters {
    UiSettingsRouters {
        public: Router::new()
            .route(GET_UI_SETTINGS_PATH, get(get_ui_settings))
            .with_state(state.clone()),
        keyed: Router::new()
            .route(UPDATE_UI_SETTINGS_PATH, patch(update_ui_settings))
            .with_state(state),
    }
}

async fn get_ui_settings(State(state): State<UiSettingsRoutesState>) -> Response {
    match get_response(&state).await {
        Ok(settings) => Json(settings).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn update_ui_settings(
    State(state): State<UiSettingsRoutesState>,
    authenticated: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = authenticated else {
        return unauthenticated();
    };
    let decoded = match decode_ui_settings_patch(&body) {
        Ok(decoded) => decoded,
        Err(error) => {
            return UiSettingsRouteError::Validation(vec![error.issue()]).into_response();
        }
    };
    let caller = match PatchCaller::from_principal(&context.principal) {
        Ok(caller) => caller,
        Err(error) => return error.into_response(),
    };
    match patch_response(&state, &caller, &decoded).await {
        Ok(updated) => Json(updated).into_response(),
        Err(error) => error.into_response(),
    }
}
