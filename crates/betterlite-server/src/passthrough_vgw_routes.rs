use std::sync::Arc;

use axum::Router;
use axum::response::IntoResponse;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::gigachat_route::Settings as GigachatRouteSettings;
use betterlite_http::gigachat_tokens::tokens::GigachatTokens;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::watsonx_auth::WatsonxAuth;

use crate::api::proxy_endpoint_support::ModelNameCatalog;
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_processor::PassthroughProcessor;
use crate::passthrough_route_helpers::router_relay::RouterPassthrough;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;

mod body;
mod gigachat;
mod gigachat_router;
mod request;
mod vllm;
mod watsonx;

// the Starlette catch-all also matches an empty endpoint, which matchit spells as the bare trailing slash
const VLLM_PATH: &str = "/vllm/{*endpoint}";
const VLLM_ROOT_PATH: &str = "/vllm/";
const GIGACHAT_PATH: &str = "/gigachat/{*endpoint}";
const GIGACHAT_ROOT_PATH: &str = "/gigachat/";
const WATSONX_PATH: &str = "/watsonx/{*endpoint}";
const WATSONX_ROOT_PATH: &str = "/watsonx/";

// Router.get_model_names as the router-model check reads it
pub type CatalogSource = dyn ModelNameCatalog + Send + Sync;

// the ports the three provider routes call, built once per mount
pub struct VgwRouteDeps<P> {
    // create_pass_through_route as B3615's factory builds and calls it
    pub routes: Arc<dyn PassThroughRoutes>,
    pub credentials: Arc<PassthroughEndpointRouter>,
    // Router.get_model_names for the router-model check
    pub catalog: Option<Arc<CatalogSource>>,
    // Router.allm_passthrough_route for a router-model request
    pub router: Option<Arc<dyn RouterPassthrough>>,
    // the common passthrough processing the gigachat router path hands its record to
    pub processor: Arc<P>,
    pub tokens: Arc<dyn GigachatTokens>,
    pub gigachat_route: GigachatRouteSettings,
    pub watsonx: Arc<WatsonxAuth<ProxiedClient>>,
}

impl<P> Clone for VgwRouteDeps<P> {
    fn clone(&self) -> Self {
        Self {
            routes: Arc::clone(&self.routes),
            credentials: Arc::clone(&self.credentials),
            catalog: self.catalog.clone(),
            router: self.router.clone(),
            processor: Arc::clone(&self.processor),
            tokens: Arc::clone(&self.tokens),
            gigachat_route: self.gigachat_route.clone(),
            watsonx: Arc::clone(&self.watsonx),
        }
    }
}

// the three provider pass-through routes over every method LiteLLM declares for them
#[must_use]
pub fn router<P>(deps: VgwRouteDeps<P>) -> Router
where
    P: PassthroughProcessor<UserAPIKeyAuth, Arc<dyn RouterPassthrough>> + Send + Sync + 'static,
    P::Error: IntoResponse,
{
    let vllm_route = get(vllm::vllm_proxy_route::<P>)
        .post(vllm::vllm_proxy_route::<P>)
        .put(vllm::vllm_proxy_route::<P>)
        .delete(vllm::vllm_proxy_route::<P>)
        .patch(vllm::vllm_proxy_route::<P>);
    let gigachat_route = get(gigachat::gigachat_proxy_route::<P>)
        .post(gigachat::gigachat_proxy_route::<P>)
        .put(gigachat::gigachat_proxy_route::<P>)
        .delete(gigachat::gigachat_proxy_route::<P>)
        .patch(gigachat::gigachat_proxy_route::<P>);
    let watsonx_route = get(watsonx::watsonx_proxy_route::<P>)
        .post(watsonx::watsonx_proxy_route::<P>)
        .put(watsonx::watsonx_proxy_route::<P>)
        .delete(watsonx::watsonx_proxy_route::<P>)
        .patch(watsonx::watsonx_proxy_route::<P>);
    Router::new()
        .route(VLLM_PATH, vllm_route.clone())
        .route(VLLM_ROOT_PATH, vllm_route)
        .route(GIGACHAT_PATH, gigachat_route.clone())
        .route(GIGACHAT_ROOT_PATH, gigachat_route)
        .route(WATSONX_PATH, watsonx_route.clone())
        .route(WATSONX_ROOT_PATH, watsonx_route)
        .with_state(deps)
}

#[cfg(test)]
mod tests;
