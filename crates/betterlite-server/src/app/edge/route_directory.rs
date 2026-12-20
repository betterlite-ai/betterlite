mod registration;
mod tests;

use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use betterlite_auth::auth_route_patterns::public_routes::check_configured_public_routes;
use betterlite_openapi::docs_settings::DocsUrls;
use betterlite_server_inference::route_inspection::{
    NamedEndpoint, Route, RouteInfo, RouteInspectionError, get_app_routes,
    get_routes_for_mounted_app,
};
use serde::Serialize;

use crate::auth::failures::stage_failure_response;
use crate::routes::with_request_timeout;
use crate::state::ServerState;
use crate::virtual_key_auth::authenticate;

pub(crate) const PATH: &str = "/routes";

#[derive(Clone)]
pub struct RouteCatalog {
    entries: Arc<ArcSwap<Vec<Route>>>,
}

#[derive(Serialize)]
pub struct RouteDirectory {
    pub routes: Vec<RouteInfo>,
}

#[derive(Debug, thiserror::Error)]
pub enum RouteDirectoryError {
    #[error("the mounted route catalog is unavailable")]
    Unavailable,
}

impl IntoResponse for RouteDirectoryError {
    fn into_response(self) -> Response {
        tracing::error!(error = %self, "cannot serve the route directory");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    }
}

struct Endpoint<'route>(&'route str);

impl NamedEndpoint for Endpoint<'_> {
    fn endpoint_name(&self) -> Result<Option<&str>, RouteInspectionError> {
        Ok(Some(self.0))
    }
}

impl RouteDirectory {
    #[must_use]
    pub fn project(entries: &[Route]) -> Self {
        let mut routes = Vec::with_capacity(entries.len());
        for entry in entries {
            if let Some(name) = &entry.endpoint {
                routes.extend(get_app_routes(entry, &Endpoint(name)));
                continue;
            }
            if entry.app.is_some() && entry.path.is_some() {
                routes.extend(get_routes_for_mounted_app(entry));
            }
        }
        Self { routes }
    }
}

impl RouteCatalog {
    pub(super) fn registered(router: &Router, urls: &DocsUrls) -> Self {
        let catalog = registration::mounted(router, urls);
        tracing::debug!(count = catalog.len(), "registered proxy routes");
        Self {
            entries: Arc::new(ArcSwap::from_pointee(catalog)),
        }
    }

    pub fn replace(&self, entries: Vec<Route>) -> Result<(), RouteDirectoryError> {
        if entries.is_empty() {
            return Err(RouteDirectoryError::Unavailable);
        }
        self.entries.store(Arc::new(entries));
        Ok(())
    }
}

pub fn router() -> Router {
    let handler = get(|installed: Option<Extension<RouteCatalog>>| async move {
        let Extension(catalog) = installed.ok_or(RouteDirectoryError::Unavailable)?;
        let snapshot = catalog.entries.load_full();
        if snapshot.is_empty() {
            return Err(RouteDirectoryError::Unavailable);
        }
        Ok(Json(RouteDirectory::project(&snapshot)))
    });
    with_request_timeout(Router::new().route(PATH, handler))
}

pub(super) fn with_public_auth(directory: Router, state: &Arc<ServerState>) -> Router {
    let public = &state.config.sections.auth_route_patterns.public_routes;
    if !check_configured_public_routes(PATH, Ok(public)) {
        return directory;
    }
    directory.route_layer(from_fn_with_state(Arc::clone(state), directory_auth))
}

async fn directory_auth(
    State(server): State<Arc<ServerState>>,
    request: Request,
    next: Next,
) -> Response {
    authenticate(
        Arc::clone(&server),
        server.config.general_settings.master_key.clone(),
        request,
        next,
        stage_failure_response,
    )
    .await
}
