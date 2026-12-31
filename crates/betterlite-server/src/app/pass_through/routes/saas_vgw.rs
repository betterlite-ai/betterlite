pub mod vgw;

mod tests;

use std::sync::{Arc, PoisonError};

use axum::Router;
use axum::extract::{MatchedPath, OriginalUri, Path, Request, State};
use axum::http::header::{ALLOW, LOCATION};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{MethodFilter, on};
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::passthrough_request_policies::Settings as PassThroughTimeoutSettings;
use betterlite_config::sections::tinyfish_route::Raw as TinyfishRouteRaw;
use betterlite_config::sections::{Section as _, Sections};
use betterlite_core::api::request_body::RequestBodyInput;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use tokio::sync::Mutex as AsyncMutex;

use super::deps::runtime::ServicePrices;
use super::deps::{PassThroughState, RequestRoutes};
use crate::api::vector_file_routes::failure::detail_response;
use crate::app::pass_through::{IntakeDone, configured_route};
use crate::cost_service::CostService;
use crate::docs_routes::redirect_location;
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::passthrough_saas_routes::assembly::assembly_ai_route;
use crate::passthrough_saas_routes::body::request_body_bytes;
use crate::passthrough_saas_routes::deps::SaasRouteDeps;
use crate::passthrough_saas_routes::fal::fal_ai_route;
use crate::passthrough_saas_routes::tinyfish::tinyfish_route;
use crate::request_host::RequestHost;
use crate::saml_entrypoints::error::internal_error;
use crate::server::listener::RequestScheme;
use crate::state::ServerState;

type MountState = State<Arc<SaasMount>>;

const LISTED_METHODS: &str = "GET, POST, PUT, DELETE, PATCH";
const TINYFISH_METHODS: &str = "GET, POST";
const TINYFISH_ROOT: &str = "/tinyfish/";
const ROOTS: [&str; 4] = ["/fal_ai/", "/assemblyai/", "/eu.assemblyai/", TINYFISH_ROOT];

// what stays fixed for the mount; the values LiteLLM reads with os.getenv on every call are read per request
struct SaasMount {
    routes: Arc<RequestRoutes>,
    credentials: SharedEndpointRouter,
    prices: Arc<ServicePrices>,
    passthrough_timeout: PassThroughTimeoutSettings,
}

impl SaasMount {
    // LiteLLM reads the queue base and the key fallback in one synchronous call, so both read one copy of the live map
    async fn deps(&self) -> Result<Arc<SaasRouteDeps>, ConfigError> {
        let live = &self.credentials.secrets;
        let environment = live.environment.lock().await.clone();
        let fal_queue_base = Sections::fal_queue_settings(&environment).1;
        let tinyfish = TinyfishRouteRaw::default().convert(&environment)?;
        let snapshot = LiveSecrets {
            lookup: Arc::clone(&live.lookup),
            environment: Arc::new(AsyncMutex::new(environment)),
        };
        let credentials = SharedEndpointRouter {
            router: Arc::clone(&self.credentials.router),
            secrets: snapshot,
        };
        Ok(Arc::new(SaasRouteDeps {
            routes: Arc::<RequestRoutes>::clone(&self.routes),
            credentials: Arc::new(credentials),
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
        credentials: SharedEndpointRouter {
            router: credentials,
            secrets,
        },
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
        // The edge replaces default fallbacks after auth, bypassing method_error and advertising HEAD.
        .method_not_allowed_fallback(StatusCode::METHOD_NOT_ALLOWED)
        .with_state(saas)
}

pub(crate) fn matched_root(matched: &MatchedPath) -> Option<&'static str> {
    let pattern = matched.as_str();
    ROOTS
        .into_iter()
        .find(|root| matches!(pattern.strip_prefix(*root), Some("" | "{*endpoint}")))
}

// the auth stage calls this first: Starlette picks the route, its redirect or its 405 before any dependency runs
pub(crate) fn method_error(route: &str, request: &Request) -> Option<Response> {
    let Some(matched) = request.extensions().get::<MatchedPath>() else {
        if !ROOTS.iter().any(|root| root.trim_end_matches('/') == route) {
            return None;
        }
        // Starlette redirects only once no route, a configured endpoint at the slashless path included, matched
        let server = request.extensions().get::<Arc<ServerState>>()?;
        let table = &server.shared.config_sync.pass_through.routes;
        return configured_route(table, request)
            .is_none()
            .then(|| slash_redirect(route, request));
    };
    let root = matched_root(matched)?;
    let method = request.method();
    // FastAPI adds no HEAD to these routes, unlike axum's GET
    let listed = if root == TINYFISH_ROOT {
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
    mut request: Request,
) -> Response {
    if let Some(IntakeDone(done)) = request.extensions_mut().remove::<IntakeDone>() {
        // Configured public routes skip key auth and reach us with the upload still streaming.
        if request.extensions().get::<RequestBodyInput>().is_none()
            && let Err(response) = request_body_bytes(&mut request).await
        {
            return *response;
        }
        done.notify_one();
    }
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

// Starlette builds the target from the client's URL, root path and query included, and the connection's scheme
fn slash_redirect(route: &str, request: &Request) -> Response {
    let routed = request.uri();
    let original = request
        .extensions()
        .get::<OriginalUri>()
        .map_or(routed, |seen| &seen.0);
    let root = original
        .path()
        .strip_suffix(routed.path())
        .unwrap_or_default();
    let authority = RequestHost::read(original, request.headers()).authority;
    let scheme = match (
        original.scheme_str(),
        request.extensions().get::<RequestScheme>().copied(),
    ) {
        (Some(given), _) => given,
        (None, Some(RequestScheme::Https)) => "https",
        (None, Some(RequestScheme::Http) | None) => "http",
    };
    let mut location = if authority.is_empty() {
        String::new()
    } else {
        format!("{scheme}://{authority}")
    };
    location.push_str(root);
    location.push_str(route);
    location.push('/');
    if let Some(query) = original.query() {
        location.push('?');
        location.push_str(query);
    }
    let quoted = redirect_location(None, &location);
    (StatusCode::TEMPORARY_REDIRECT, [(LOCATION, quoted)]).into_response()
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
