pub mod vgw;

mod tests;

use std::sync::{Arc, PoisonError};

use axum::Router;
use axum::extract::{MatchedPath, Path, Request, State};
use axum::http::header::{ALLOW, LOCATION};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{MethodFilter, any, on};
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::passthrough_request_policies::Settings as PassThroughTimeoutSettings;
use betterlite_config::sections::tinyfish_route::Raw as TinyfishRouteRaw;
use betterlite_config::sections::{Section as _, Sections};
use betterlite_provider::pricing::grounding::ProviderFormulas;

use super::deps::runtime::ServicePrices;
use super::deps::{PassThroughState, RequestRoutes};
use crate::api::vector_file_routes::failure::detail_response;
use crate::cost_service::CostService;
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::passthrough_saas_routes::assembly::assembly_ai_route;
use crate::passthrough_saas_routes::deps::SaasRouteDeps;
use crate::passthrough_saas_routes::fal::fal_ai_route;
use crate::passthrough_saas_routes::tinyfish::tinyfish_route;
use crate::request_host::RequestHost;
use crate::saml_entrypoints::error::internal_error;

type MountState = State<Arc<SaasMount>>;

const LISTED_METHODS: &str = "GET, POST, PUT, DELETE, PATCH";
const TINYFISH_METHODS: &str = "GET, POST";
const TINYFISH_ROOT: &str = "/tinyfish/";
const ROOTS: [&str; 4] = ["/fal_ai/", "/assemblyai/", "/eu.assemblyai/", TINYFISH_ROOT];

// what stays fixed for the mount; the values LiteLLM reads with os.getenv on every call are read per request
struct SaasMount {
    routes: Arc<RequestRoutes>,
    credentials: Arc<SharedEndpointRouter>,
    prices: Arc<ServicePrices>,
    passthrough_timeout: PassThroughTimeoutSettings,
}

impl SaasMount {
    // the key lookup reads this same live map, so a reload moves the queue base and the key together
    async fn deps(&self) -> Result<Arc<SaasRouteDeps>, ConfigError> {
        let environment = self.credentials.secrets.environment.lock().await;
        let fal_queue_base = Sections::fal_queue_settings(&*environment).1;
        let tinyfish = TinyfishRouteRaw::default().convert(&*environment)?;
        drop(environment);
        Ok(Arc::new(SaasRouteDeps {
            routes: Arc::<RequestRoutes>::clone(&self.routes),
            credentials: Arc::<SharedEndpointRouter>::clone(&self.credentials),
            prices: Arc::<ServicePrices>::clone(&self.prices),
            fal_queue_base,
            tinyfish_route: tinyfish,
            passthrough_timeout: self.passthrough_timeout,
        }))
    }
}

enum Family {
    Fal,
    AssemblyAi,
    TinyFish,
}

pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let with_vgw = vgw::mount(router, ps);
    match &ps.routes.server.cost_service.service {
        Ok(service) => with_vgw.merge(saas_routes(Arc::new(saas_mount(ps, service)))),
        Err(error) => {
            tracing::error!(%error, "the cost service did not build, so the Fal, AssemblyAI and TinyFish pass-through routes are not mounted");
            with_vgw
        }
    }
}

fn saas_mount(ps: &PassThroughState, service: &Arc<CostService<ProviderFormulas>>) -> SaasMount {
    let credentials = Arc::clone(&ps.registries.credentials);
    let secrets = credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .secrets
        .clone();
    SaasMount {
        routes: Arc::<RequestRoutes>::clone(&ps.routes),
        credentials: Arc::new(SharedEndpointRouter {
            router: credentials,
            secrets,
        }),
        prices: Arc::new(ServicePrices(Arc::clone(service))),
        passthrough_timeout: ps.config.sections.passthrough_request_policies,
    }
}

// Starlette's path converter also matches an empty endpoint, which an axum wildcard never captures
fn saas_routes(saas: Arc<SaasMount>) -> Router {
    let listed = MethodFilter::GET
        .or(MethodFilter::POST)
        .or(MethodFilter::PUT)
        .or(MethodFilter::DELETE)
        .or(MethodFilter::PATCH);
    let fal = on(
        listed,
        |state: MountState, endpoint: Option<Path<String>>, request: Request| {
            dispatch(Family::Fal, state, endpoint, request)
        },
    );
    let assembly = on(
        listed,
        |state: MountState, endpoint: Option<Path<String>>, request: Request| {
            dispatch(Family::AssemblyAi, state, endpoint, request)
        },
    );
    let tinyfish = on(
        MethodFilter::GET.or(MethodFilter::POST),
        |state: MountState, endpoint: Option<Path<String>>, request: Request| {
            dispatch(Family::TinyFish, state, endpoint, request)
        },
    );
    Router::new()
        .route("/fal_ai/", fal.clone())
        .route("/fal_ai/{*endpoint}", fal)
        .route("/assemblyai/", assembly.clone())
        .route("/assemblyai/{*endpoint}", assembly.clone())
        .route("/eu.assemblyai/", assembly.clone())
        .route("/eu.assemblyai/{*endpoint}", assembly)
        .route(TINYFISH_ROOT, tinyfish.clone())
        .route("/tinyfish/{*endpoint}", tinyfish)
        .with_state(saas)
        .merge(slash_redirects())
}

fn slash_redirects() -> Router {
    let mut slashless = Router::new();
    for root in ROOTS {
        let redirect = any(|request: Request| async move { slash_redirect(&request) });
        slashless = slashless.route(root.trim_end_matches('/'), redirect);
    }
    slashless
}

// the auth stage calls this first: Starlette picks the route, its redirect or its 405 before any dependency runs
pub(crate) fn method_error(route: &str, request: &Request) -> Option<Response> {
    let pattern = request.extensions().get::<MatchedPath>()?.as_str();
    if ROOTS
        .iter()
        .any(|root| root.trim_end_matches('/') == pattern)
    {
        return Some(slash_redirect(request));
    }
    let root = ROOTS.iter().find(|root| pattern.starts_with(**root))?;
    let method = request.method();
    // FastAPI adds no HEAD to these routes, unlike axum's GET
    let listed = if *root == TINYFISH_ROOT {
        matches!(*method, Method::GET | Method::POST)
    } else {
        matches!(
            *method,
            Method::GET | Method::POST | Method::PUT | Method::DELETE | Method::PATCH
        )
    };
    if listed {
        return None;
    }
    let refusal = detail_response(405, "Method Not Allowed");
    Some(([(ALLOW, first_partial(route))], refusal).into_response())
}

async fn dispatch(
    family: Family,
    State(saas): MountState,
    endpoint: Option<Path<String>>,
    request: Request,
) -> Response {
    let deps = match saas.deps().await {
        Ok(deps) => deps,
        Err(error) => {
            tracing::error!(%error, "the SaaS pass-through settings could not be read from the environment");
            return internal_error();
        }
    };
    let captured = endpoint.unwrap_or_else(|| Path(String::new()));
    match family {
        Family::Fal => fal_ai_route(State(deps), captured, request).await,
        Family::AssemblyAi => assembly_ai_route(State(deps), captured, request).await,
        Family::TinyFish => tinyfish_route(State(deps), captured, request).await,
    }
}

// Starlette's redirect_slashes answers any method once the slash form matches a route
fn slash_redirect(request: &Request) -> Response {
    let uri = request.uri();
    let host = RequestHost::read(uri, request.headers());
    let mut location = if host.authority.is_empty() {
        String::new()
    } else {
        format!("{}://{}", host.scheme, host.authority)
    };
    location.push_str(uri.path());
    location.push('/');
    if let Some(query) = uri.query() {
        location.push('?');
        location.push_str(query);
    }
    (StatusCode::TEMPORARY_REDIRECT, [(LOCATION, location)]).into_response()
}

// Starlette answers 405 with the first route whose path matched, and LiteLLM's native file and batch routes come first
fn first_partial(route: &str) -> &'static str {
    let resource = ROOTS
        .iter()
        .find_map(|root| route.strip_prefix(root)?.strip_prefix("v1/"));
    let native = resource.map(|text| {
        text.split_once('/')
            .map_or((text, false), |(collection, _item)| (collection, true))
    });
    match native {
        Some(("files" | "batches", true)) => "GET",
        Some(("files" | "batches", false)) => "POST",
        Some(_) | None if route.starts_with(TINYFISH_ROOT) => TINYFISH_METHODS,
        Some(_) | None => LISTED_METHODS,
    }
}
