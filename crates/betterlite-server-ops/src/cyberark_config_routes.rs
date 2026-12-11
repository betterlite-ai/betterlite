use self::{error::RouteError, operations::Actor, state::CyberArkState};
use crate::settings_api::audit_header::changed_by_header;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Extension, FromRequest as _, Request, State},
    routing::{get, post},
};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_server_base::{
    auth_context::AuthContext, management_guards::caller::caller_has_admin_view,
};
use betterlite_server_management::{
    config_override_support::{
        decode::decode_config_override,
        models::{ConfigOverrideSettingsResponse, OverrideKind},
    },
    sso_settings_routes::state::audit_caller_identity,
};
use serde::Serialize;

mod error;
mod operations;
mod probe;
mod runtime;
pub mod state;
pub mod store;
pub mod testing;
pub(crate) mod tests;

pub const PATH: &str = "/config_overrides/cyberark";
pub const PROBE_PATH: &str = "/config_overrides/cyberark/test_connection";

#[derive(Serialize)]
struct Success {
    status: &'static str,
    message: String,
}

pub fn router(state: CyberArkState) -> Router {
    Router::new()
        .route(PATH, get(read).post(update).delete(delete))
        .route(PROBE_PATH, post(probe))
        .layer(DefaultBodyLimit::max(65_536))
        .with_state(state)
}
fn authorize(
    caller: Option<Extension<AuthContext>>,
    read: bool,
    action: &'static str,
) -> Result<AuthContext, RouteError> {
    let context = caller.ok_or(RouteError::Unauthenticated)?.0;
    let permitted = if read {
        caller_has_admin_view(&context.principal)
    } else {
        context.principal.roles.contains(&Role::PlatformAdmin)
    };
    if permitted {
        Ok(context)
    } else {
        Err(RouteError::Forbidden(action))
    }
}
async fn read(
    State(state): State<CyberArkState>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<ConfigOverrideSettingsResponse>, RouteError> {
    authorize(caller, true, "view config overrides")?;
    Ok(Json(state.read().await?))
}
async fn update(
    State(state): State<CyberArkState>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Result<Json<Success>, RouteError> {
    let context = caller.ok_or(RouteError::Unauthenticated)?.0;
    let actor = Actor {
        identity: audit_caller_identity(Some(&context.principal)),
        changed_by: changed_by_header(request.headers()),
    };
    let bytes = Bytes::from_request(request, &()).await?;
    let decoded = decode_config_override(&bytes, OverrideKind::CyberArk)?;
    authorize(Some(Extension(context)), false, "update config overrides")?;
    state.save(decoded.values, &actor).await?;
    Ok(Json(Success {
        status: "success",
        message: "CyberArk configuration updated successfully".to_owned(),
    }))
}
async fn delete(
    State(state): State<CyberArkState>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Result<Json<Success>, RouteError> {
    let context = authorize(caller, false, "delete config overrides")?;
    let actor = Actor {
        identity: audit_caller_identity(Some(&context.principal)),
        changed_by: changed_by_header(request.headers()),
    };
    state.delete(&actor).await?;
    Ok(Json(Success {
        status: "success",
        message: "CyberArk configuration deleted successfully".to_owned(),
    }))
}
async fn probe(
    State(state): State<CyberArkState>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<Success>, RouteError> {
    authorize(caller, false, "test CyberArk connection")?;
    Ok(Json(Success {
        status: "success",
        message: state.probe().await?,
    }))
}
