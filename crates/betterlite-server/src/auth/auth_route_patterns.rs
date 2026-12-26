use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_route_patterns::canonical::{
    RequestRouteSource, ScopeFields, get_request_route,
};
use betterlite_auth::auth_route_patterns::public_routes::check_configured_public_routes;
use betterlite_auth::route_match::templates::check_route_access;
use betterlite_config::sections::auth_route_patterns::Settings;
use betterlite_core::api::claude_gateway_policy::{
    ClaudeGatewayPolicyInput, ensure_gateway_enabled,
};
use secrecy::SecretString;

use super::auth_identity::StageFailure;
use super::failures::stage_failure_response;
use super::route_match::{RouteMatchError, decoded_route_path};
use crate::api::anthropic_messages_routes::handler::{GATEWAY_PATH, MESSAGES_PATH};
use crate::api::batch_list_route::{BATCHES_PATH, V1_BATCHES_PATH};
use crate::api::claude_gateway_settings::{
    LOGS_PATH, MANAGED_SETTINGS_PATH, METRICS_PATH, TRACES_PATH,
};
use crate::api::claude_plugin_write::PLUGINS_PATH;
use crate::api::messages_token_route::{
    COUNT_TOKENS_PATH, EVENT_LOGGING_PATH, GATEWAY_COUNT_TOKENS_PATH,
};
use crate::app::cache_secrets::routes::CACHE_PATHS;
use crate::app::management::KEYED_PATHS;
use crate::app::management::memory_sso::MEMORY_ROUTES;
use crate::app::management::workflows::WORKFLOW_ROUTES;
use crate::cache_activity_routes::CACHE_ACTIVITY_PATH;
use crate::error_body::AuthenticationFailure;
use crate::error_body::unauthenticated;
use crate::state::ServerState;
use crate::virtual_key_auth::authenticate as virtual_key_authenticate;
use crate::virtual_key_auth::authorize as virtual_key_authorize;

#[path = "../routes/key_auth.rs"]
pub mod key_auth;

mod tests;

#[derive(Clone)]
pub(crate) struct AuthSettings {
    pub master_key: Option<SecretString>,
    pub routes: Settings,
}

#[derive(Clone, Copy)]
pub(crate) enum AuthDenial {
    Http,
    WebSocket,
}

pub(crate) async fn stage(
    State(settings): State<AuthSettings>,
    request: Request,
    next: Next,
) -> Response {
    let Some(path) = decoded_route_path(request.uri().path()) else {
        return RouteMatchError::Unrecognized.into_response();
    };
    // event logging has no auth dependency and a gateway alias's enable guard runs before its auth dependency
    let gateway_alias = path == GATEWAY_COUNT_TOKENS_PATH || path == GATEWAY_PATH;
    if path == EVENT_LOGGING_PATH || (gateway_alias && gateway_disabled(&request)) {
        return next.run(request).await;
    }
    // Axum's URI is the dispatched path, including any prefix removal by its enclosing router.
    let route = get_request_route(&RequestRouteSource {
        scope: Ok(Some(ScopeFields {
            path: Some(&path),
            app_root_path: None,
            root_path: None,
        })),
        url_path: &path,
    });
    if check_configured_public_routes(&route, Ok(&settings.routes.public_routes)) {
        next.run(request).await
    } else {
        let failure_response: fn(&StageFailure) -> Response = failure_response_for(&path);
        run_auth_stage(settings, request, next, failure_response, AuthDenial::Http).await
    }
}

pub(crate) async fn run_auth_stage(
    settings: AuthSettings,
    mut request: Request,
    next: Next,
    failure_response: fn(&StageFailure) -> Response,
    mode: AuthDenial,
) -> Response {
    let Some(state) = request.extensions().get::<Arc<ServerState>>().cloned() else {
        if matches!(mode, AuthDenial::WebSocket) {
            key_auth::remove_key_protocols(request.headers_mut());
        }
        return Box::pin(super::authenticate(
            State(settings.master_key),
            request,
            next,
            failure_response,
        ))
        .await;
    };
    match mode {
        AuthDenial::Http => {
            Box::pin(virtual_key_authenticate(
                state,
                settings.master_key,
                request,
                next,
                failure_response,
            ))
            .await
        }
        AuthDenial::WebSocket => {
            websocket_authorized(state, settings.master_key, request, next, failure_response).await
        }
    }
}

async fn websocket_authorized(
    state: Arc<ServerState>,
    master_key: Option<SecretString>,
    mut request: Request,
    next: Next,
    failure_response: fn(&StageFailure) -> Response,
) -> Response {
    let Some(original) = key_auth::use_decoded_route(&mut request) else {
        return empty_forbidden();
    };
    match Box::pin(virtual_key_authorize(
        state,
        master_key,
        request,
        failure_response,
    ))
    .await
    {
        Ok(mut authenticated) => {
            *authenticated.uri_mut() = original;
            key_auth::remove_key_protocols(authenticated.headers_mut());
            next.run(authenticated).await
        }
        Err(_denied) => empty_forbidden(),
    }
}

// uvicorn closes a WebSocket handshake before accept with an empty 403
pub(crate) fn empty_forbidden() -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::FORBIDDEN;
    response
}

fn failure_response_for(path: &str) -> fn(&StageFailure) -> Response {
    let plugin_route = path == PLUGINS_PATH
        || path
            .strip_prefix(PLUGINS_PATH)
            .is_some_and(|rest| rest.starts_with('/'));
    let gateway_route =
        [MANAGED_SETTINGS_PATH, METRICS_PATH, LOGS_PATH, TRACES_PATH].contains(&path);
    if path == CACHE_ACTIVITY_PATH
        || KEYED_PATHS.contains(&path)
        || CACHE_PATHS.contains(&path)
        || check_route_access(path, &MEMORY_ROUTES)
        || check_route_access(path, &WORKFLOW_ROUTES)
        || plugin_route
        || gateway_route
        || path == COUNT_TOKENS_PATH
        || path == GATEWAY_COUNT_TOKENS_PATH
        || path == MESSAGES_PATH
        || path == GATEWAY_PATH
        || path == BATCHES_PATH
        || path == V1_BATCHES_PATH
        || is_provider_batch_list_path(path)
    {
        dependency_failure_response
    } else {
        stage_failure_response
    }
}

fn is_provider_batch_list_path(path: &str) -> bool {
    path.strip_suffix("/v1/batches")
        .and_then(|provider| provider.strip_prefix('/'))
        .is_some_and(|provider| !provider.is_empty() && !provider.contains('/'))
}

// the enable guard reads the resolved policy the outer Extension layer carries, before any stage authenticates
fn gateway_disabled(request: &Request) -> bool {
    request
        .extensions()
        .get::<Arc<ServerState>>()
        .is_some_and(|state| {
            let policy =
                ClaudeGatewayPolicyInput::from(&state.config.sections.claude_gateway_policy);
            ensure_gateway_enabled(&policy).is_err()
        })
}

// Dependency auth returns a 401 for a missing credential.
fn dependency_failure_response(failure: &StageFailure) -> Response {
    if matches!(
        failure,
        StageFailure::Authentication(authentication)
            if matches!(
                **authentication,
                AuthenticationFailure::Missing
            )
    ) {
        return unauthenticated();
    }
    stage_failure_response(failure)
}
