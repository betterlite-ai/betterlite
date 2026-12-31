pub mod vgw;

mod tests;

use std::sync::{Arc, PoisonError};

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{Method, Uri, header::ALLOW};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{MethodFilter, on};
use betterlite_config::sections::Sections;
use betterlite_provider::pricing::grounding::ProviderFormulas;

use super::deps::runtime::ServicePrices;
use super::deps::{PassThroughState, RequestRoutes};
use crate::api::vector_file_routes::failure::detail_response;
use crate::cost_service::CostService;
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::passthrough_saas_routes::assembly::assembly_ai_route;
use crate::passthrough_saas_routes::deps::SaasRouteDeps;
use crate::passthrough_saas_routes::fal::fal_ai_route;
use crate::passthrough_saas_routes::router::router as saas_router;
use crate::passthrough_saas_routes::tinyfish::tinyfish_route;

type SaasState = State<Arc<SaasRouteDeps>>;

const LISTED_METHODS: &str = "GET, POST, PUT, DELETE, PATCH";
const TINYFISH_METHODS: &str = "GET, POST";
const TINYFISH_ROOT: &str = "/tinyfish/";

pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let with_saas = match &ps.routes.server.cost_service.service {
        Ok(service) => {
            let deps = Arc::new(saas_deps(ps, service));
            // FastAPI lists no HEAD on these routes, so axum's implicit HEAD on GET is refused like any unlisted method
            let routes = saas_router(Arc::clone(&deps))
                .merge(root_routes(deps))
                .route_layer(from_fn(refuse_head))
                .method_not_allowed_fallback(|uri: Uri| async move { refusal(uri.path()) });
            router.merge(routes)
        }
        Err(error) => {
            tracing::error!(%error, "the cost service did not build, so the Fal, AssemblyAI and TinyFish pass-through routes are not mounted");
            router
        }
    };
    vgw::mount(with_saas, ps)
}

fn saas_deps(ps: &PassThroughState, service: &Arc<CostService<ProviderFormulas>>) -> SaasRouteDeps {
    let credentials = Arc::clone(&ps.registries.credentials);
    let secrets = credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .secrets
        .clone();
    let sections = &ps.config.sections;
    SaasRouteDeps {
        routes: Arc::<RequestRoutes>::clone(&ps.routes),
        credentials: Arc::new(SharedEndpointRouter {
            router: credentials,
            secrets,
        }),
        prices: Arc::new(ServicePrices(Arc::clone(service))),
        fal_queue_base: Sections::fal_queue_settings(ps.environment.as_ref()).1,
        tinyfish_route: sections.tinyfish_route,
        passthrough_timeout: sections.passthrough_request_policies,
    }
}

// Starlette's path converter also matches an empty endpoint, which an axum wildcard never captures
fn root_routes(deps: Arc<SaasRouteDeps>) -> Router {
    let listed = MethodFilter::GET
        .or(MethodFilter::POST)
        .or(MethodFilter::PUT)
        .or(MethodFilter::DELETE)
        .or(MethodFilter::PATCH);
    let assembly = on(listed, |state: SaasState, request: Request| {
        assembly_ai_route(state, Path(String::new()), request)
    });
    let fal = on(listed, |state: SaasState, request: Request| {
        fal_ai_route(state, Path(String::new()), request)
    });
    let tinyfish = on(
        MethodFilter::GET.or(MethodFilter::POST),
        |state: SaasState, request: Request| tinyfish_route(state, Path(String::new()), request),
    );
    Router::new()
        .route("/fal_ai/", fal)
        .route("/assemblyai/", assembly.clone())
        .route("/eu.assemblyai/", assembly)
        .route(TINYFISH_ROOT, tinyfish)
        .with_state(deps)
}

async fn refuse_head(request: Request, next: Next) -> Response {
    if *request.method() == Method::HEAD {
        return refusal(request.uri().path());
    }
    next.run(request).await
}

fn refusal(path: &str) -> Response {
    let allow = if path.starts_with(TINYFISH_ROOT) {
        TINYFISH_METHODS
    } else {
        LISTED_METHODS
    };
    ([(ALLOW, allow)], detail_response(405, "Method Not Allowed")).into_response()
}
