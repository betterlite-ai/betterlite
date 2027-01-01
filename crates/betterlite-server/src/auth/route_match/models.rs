use std::sync::{Arc, Weak};

use crate::app::admin;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::max_body_bytes;
use crate::auth::failures::{stage_failure_response, unreadable_body_response};
use crate::auto_router_read_api::READ_PATHS;
use crate::router_settings::ROUTE_PATHS;
use crate::routes::model_public_settings::{MAKE_PUBLIC_PATH, USEFUL_LINKS_PATH};
use crate::shadow_eval_results::SHADOW_EVAL_ROUTES;
use crate::state::ServerState;
use crate::virtual_key_auth::authorize;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::auth_route_patterns::public_routes::check_configured_public_routes;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::templates::{RouteValue, route_matches_pattern};
use betterlite_server_ops::public_endpoints::model_hub::{MODEL_HUB_FACET_PATH, MODEL_HUB_PATH};
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;

// LiteLLM serves both writes from its management endpoints but lists neither path in management_routes
const MODEL_BLOCK_ROUTES: [&str; 2] = ["/model/block", "/model/unblock"];
// model_deprecations serves both spellings, and no admitted table carries either
const MODEL_DEPRECATION_ROUTES: [&str; 2] = ["/model/deprecations", "/v1/model/deprecations"];
// the v1 hub declares user_api_key_auth; admission is not its no-key set, so an unknown facet still needs a key
const PUBLIC_MODEL_HUB_ROUTES: [&str; 2] = [MODEL_HUB_PATH, MODEL_HUB_FACET_PATH];

pub(super) fn admits(route: &str) -> bool {
    route == MAKE_PUBLIC_PATH
        || route == USEFUL_LINKS_PATH
        || MODEL_BLOCK_ROUTES.contains(&route)
        || MODEL_DEPRECATION_ROUTES.contains(&route)
        || ROUTE_PATHS.contains(&route)
        || READ_PATHS.contains(&route)
        || admin::models::PATHS.contains(&route)
        || SHADOW_EVAL_ROUTES
            .iter()
            .chain(&PUBLIC_MODEL_HUB_ROUTES)
            .any(|pattern| route_matches_pattern(&RouteValue::Text(route), pattern))
}

pub(super) fn is_write(request: &Request) -> bool {
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    matches!(
        (path, request.method().as_str()),
        (Some("/model/new"), "POST") | (Some("/model/{model_id}/update"), "PATCH")
    )
}

// B378 checks the actual key and submitted fields, before model decoding adds generated ids and defaults.
pub(super) struct Submission {
    pub actor: UserAPIKeyAuth,
    pub body: Bytes,
}

impl Submission {
    pub(super) fn current() -> Option<Arc<Self>> {
        Context::current()
            .get::<Weak<Self>>()
            .and_then(Weak::upgrade)
    }
}

pub(super) async fn capture(request: Request, next: Next, route: &str) -> Response {
    let Some(server) = request.extensions().get::<Arc<ServerState>>().cloned() else {
        return next.run(request).await;
    };
    let public = &server.config.sections.auth_route_patterns.public_routes;
    if check_configured_public_routes(route, Ok(public)) {
        return next.run(request).await;
    }
    let master = server.config.general_settings.master_key.clone();
    let auth = authorize(server, master, request, stage_failure_response);
    let authorized = match Box::pin(auth).await {
        Ok(authenticated) => authenticated,
        Err(denial) => return *denial.response,
    };
    let actor = authorized
        .extensions()
        .get::<AuthContext>()
        .and_then(|context| context.principal.source_key.0.clone());
    let Some(actor) = actor else {
        return next.run(authorized).await;
    };
    let limit = max_body_bytes(&authorized);
    let (parts, stream) = authorized.into_parts();
    let Ok(body) = to_bytes(stream, limit).await else {
        return unreadable_body_response();
    };
    let forwarded = Request::from_parts(parts, Body::from(body.clone()));
    let submission = Arc::new(Submission { actor, body });
    // The local context key is private and weak so no trace or background task can retain the request.
    let scope = Context::current_with_value(Arc::downgrade(&submission));
    next.run(forwarded).with_context(scope).await
}
