use super::{
    error::RouteError,
    operations::{self, Actor},
    probe::test_connection,
    state::VaultState,
};
use axum::{
    Json,
    body::Bytes,
    extract::{Extension, State},
    http::HeaderMap,
    response::{IntoResponse as _, Response},
};
use betterlite_auth::auth_identity::{records::Principal, roles::Role};
use betterlite_server_base::{
    auth_context::AuthContext, error_body::unauthenticated,
    management_guards::caller::caller_has_admin_view,
};
use betterlite_server_management::{
    config_override_support::{decode::decode_config_override, models::OverrideKind},
    sso_settings_routes::state::audit_caller_identity,
};

pub(super) async fn read(
    State(state): State<VaultState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    if !caller_has_admin_view(&context.principal) {
        return RouteError::Forbidden("view config overrides").into_response();
    }
    match operations::read(&state).await {
        Ok(reply) => Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn save(
    State(state): State<VaultState>,
    caller: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let values = match decode_config_override(&body, OverrideKind::HashicorpVault) {
        Ok(decoded) => decoded.values,
        Err(error) => return RouteError::Decode(error).into_response(),
    };
    if !context.principal.roles.contains(&Role::PlatformAdmin) {
        return RouteError::Forbidden("update config overrides").into_response();
    }
    match operations::save(&state, values, &actor(&context.principal, &headers)).await {
        Ok(reply) => Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn delete(
    State(state): State<VaultState>,
    caller: Option<Extension<AuthContext>>,
    headers: HeaderMap,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    if !context.principal.roles.contains(&Role::PlatformAdmin) {
        return RouteError::Forbidden("delete config overrides").into_response();
    }
    match operations::delete(&state, &actor(&context.principal, &headers)).await {
        Ok(reply) => Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn probe(
    State(state): State<VaultState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    if !context.principal.roles.contains(&Role::PlatformAdmin) {
        return RouteError::Forbidden("test Vault connection").into_response();
    }
    match test_connection(&state).await {
        Ok(reply) => Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

fn actor(principal: &Principal, headers: &HeaderMap) -> Actor {
    let changed_by = headers
        .get("litellm-changed-by")
        .map(|value| value.as_bytes().iter().copied().map(char::from).collect());
    Actor {
        caller: audit_caller_identity(Some(principal)),
        changed_by,
    }
}
