pub mod adapters;

mod tests;

use std::sync::{Arc, PoisonError};

use axum::Router;
use axum::extract::Request;
use axum::http::header::ALLOW;
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse as _, Response};
use betterlite_http::gigachat_tokens::authenticator::GigachatAuthenticator;
use betterlite_http::gigachat_tokens::runtime::SystemRuntime;
use betterlite_openai::watsonx_auth::WatsonxAuth;
use betterlite_openai::watsonx_auth::environment::WatsonxEnvironment;
use betterlite_openai::watsonx_auth::error::WatsonxError;
use chrono::Utc;

use self::adapters::{LiveModelNames, RenderedProcessor};
use crate::app::pass_through::llm_pipeline::router_hop::RouterHop;
use crate::app::pass_through::routes::deps::{PassThroughState, RequestRoutes};
use crate::health_shared::cached::epoch_seconds;
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::passthrough_route_helpers::router_relay::RouterPassthrough;
use crate::passthrough_vgw_routes::{VgwRouteDeps, router as vgw_router};

// Starlette's 405 lists the route's own methods, and FastAPI's api_route adds no HEAD to them
const LISTED_METHODS: &str = "GET, POST, PUT, DELETE, PATCH";

pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    match route_deps(ps) {
        Ok(deps) => router.merge(vgw_router(deps).route_layer(from_fn(refuse_head))),
        Err(error) => {
            tracing::error!(%error, "the Watsonx token cache cannot be built, so the VLLM, GigaChat and Watsonx pass-through routes are not mounted");
            router
        }
    }
}

// B3627's ports, built once per mount: the request routes, the shared credential router and its live secrets, the router hop and the pipeline
fn route_deps(ps: &PassThroughState) -> Result<VgwRouteDeps<RenderedProcessor>, WatsonxError> {
    let shared = &ps.routes.server.shared;
    let credentials = Arc::clone(&ps.registries.credentials);
    let secrets = credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .secrets
        .clone();
    let error_body = &ps.config.sections.error_body_call_id;
    let hop = ps.pipeline.router_hop.as_ref().map(|installed| {
        let port: Arc<dyn RouterPassthrough> = Arc::<RouterHop>::clone(installed);
        port
    });
    Ok(VgwRouteDeps {
        routes: Arc::<RequestRoutes>::clone(&ps.routes),
        credentials: Arc::new(SharedEndpointRouter {
            router: credentials,
            secrets: secrets.clone(),
        }),
        catalog: Some(Arc::new(LiveModelNames {
            views: Arc::clone(&shared.router_views),
        })),
        router: hop,
        processor: Arc::new(RenderedProcessor {
            processor: Arc::clone(&ps.pipeline.processor),
            include_call_id: error_body.include_call_id_in_error_body,
        }),
        // one authenticator per mount, so its token cache serves every request
        tokens: Arc::new(GigachatAuthenticator::new(
            secrets,
            shared.http.client.clone(),
            SystemRuntime,
        )),
        watsonx: Arc::new(WatsonxAuth::new(
            WatsonxEnvironment::from_lookup(ps.environment.as_ref()),
            shared.http.clone(),
            Arc::new(|| epoch_seconds(Utc::now())),
        )?),
    })
}

// axum's get() also hands HEAD to the GET handler, where LiteLLM's route answers 405
async fn refuse_head(request: Request, next: Next) -> Response {
    if request.method() == Method::HEAD {
        return (StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, LISTED_METHODS)]).into_response();
    }
    next.run(request).await
}
