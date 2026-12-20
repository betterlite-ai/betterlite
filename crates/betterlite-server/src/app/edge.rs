pub mod layers;
pub mod lens;
pub mod openapi;
pub mod route_directory;
pub mod ui;

mod tests;

use std::collections::BTreeMap;
use std::future::{Ready, ready};
use std::sync::Arc;

use crate::auth::failures::stage_failure_response;
use crate::virtual_key_auth::authenticate;
use axum::extract::{Request, State};
use axum::middleware::{Next, from_fn_with_state};
use axum::{Extension, Router};
use betterlite_auth::auth_route_patterns::public_routes::check_configured_public_routes;
use betterlite_config::loader::startup::process_environment;
use betterlite_openapi::docs_settings::{DocsEnv, DocsUrls};
use betterlite_server_base::middleware::billable_request_metrics::record_billable_request;
use betterlite_server_ops::prometheus_auth_middleware::{
    PrometheusAuthMiddleware, prometheus_auth,
};

use self::layers::{billable, cors, error_map, metrics, release, server_span};
use crate::docs_routes::{DocsRouteConfig, docs_router};
use crate::public_endpoints::providers::providers_routes;
use crate::state::ServerState;

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let mut directory = route_directory::router();
    let additional = &state.config.sections.auth_route_patterns.public_routes;
    // The outer auth stage skips configured public paths entirely, but get_routes always has the dependency.
    if check_configured_public_routes(route_directory::PATH, Ok(additional)) {
        directory = directory.route_layer(from_fn_with_state(
            Arc::clone(state),
            |State(server): State<Arc<ServerState>>, request: Request, next: Next| async move {
                let key = server.config.general_settings.master_key.clone();
                authenticate(server, key, request, next, stage_failure_response).await
            },
        ));
    }
    router.merge(directory)
}

fn docs_urls(environment: &BTreeMap<String, String>) -> DocsUrls {
    DocsEnv {
        docs_url: environment.get("DOCS_URL").cloned(),
        redoc_url: environment.get("REDOC_URL").cloned(),
        openapi_url: environment.get("OPENAPI_URL").cloned(),
        no_docs: environment.get("NO_DOCS").cloned(),
        no_redoc: environment.get("NO_REDOC").cloned(),
        no_openapi: environment.get("NO_OPENAPI").cloned(),
        root_redirect_url: environment.get("ROOT_REDIRECT_URL").cloned(),
    }
    .resolve()
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let environment = process_environment();
    let resolved = docs_urls(&environment);
    let server_root_path = state
        .config
        .sections
        .request_root_paths
        .server_root_path
        .clone();
    let title = state.config.sections.public_discovery.docs_title.clone();
    let docs = docs_router(DocsRouteConfig {
        urls: resolved.clone(),
        title: title.clone(),
        server_root_path: server_root_path.clone(),
    });
    let document =
        openapi::document_router(resolved.openapi_url.as_deref(), &server_root_path, &title);
    let public = router.merge(providers_routes()).merge(docs).merge(document);
    let with_metrics = metrics::mount(public, state);
    ui::mount(with_metrics, &environment, &server_root_path)
}

#[cfg_attr(test, mutants::skip)]
pub fn start(_state: &Arc<ServerState>) -> Ready<()> {
    // the area owner fills this startup step
    ready(())
}

pub fn wrap(router: Router, state: &Arc<ServerState>) -> Router {
    let environment = process_environment();
    let policy = server_span::policy(&environment);
    let catalog = route_directory::RouteCatalog::registered(&router, &docs_urls(&environment));
    let auth = PrometheusAuthMiddleware::new(
        &state.config.sections.auth_headers,
        Arc::new(metrics::VirtualKey(Arc::clone(state))),
    );
    let application = error_map::install(router)
        .layer(Extension(catalog))
        .layer(from_fn_with_state(
            cors::settings(&environment),
            cors::apply,
        ))
        .layer(from_fn_with_state(auth, prometheus_auth))
        .layer(from_fn_with_state(
            billable::metrics(&state.shared),
            record_billable_request,
        ))
        .layer(from_fn_with_state(Arc::clone(state), release))
        .layer(from_fn_with_state(
            (Arc::clone(state), policy.is_some()),
            error_map::catch,
        ));
    match policy {
        Some(active) => application.layer(from_fn_with_state(Arc::new(active), server_span::trace)),
        None => application,
    }
}
