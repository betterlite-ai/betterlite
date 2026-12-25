use std::sync::Arc;

use async_trait::async_trait;
use axum::response::Response;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_error::proxy_exception::ProxyException;

use crate::pass_through_lifecycle::handler::PassThroughHandler;
use crate::passthrough_route_factory::ports::{Adapters, CompletionService, SseOpener};
use crate::passthrough_route_factory::{
    EndpointCall, FactoryParts, PassThroughRouteParams, RouteFactoryDeps, UrlEndpoints,
    create_pass_through_route,
};

// create_pass_through_route(endpoint=..., target=..., custom_headers=..., is_streaming_request=...) and the call on it
#[async_trait]
pub trait PassThroughRoutes: Send + Sync {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>>;
}

// the server's own factory: every call builds the endpoint over the one PassThroughHandler
pub struct HandlerRoutes {
    pub handler: Arc<PassThroughHandler>,
    pub completion: Arc<CompletionService>,
    pub adapters: Arc<dyn Adapters>,
    pub sse: Arc<dyn SseOpener>,
    pub ping_interval_seconds: Option<PingSetting>,
}

#[async_trait]
impl PassThroughRoutes for HandlerRoutes {
    // No test in this module builds a PassThroughHandler, whose ten deps span the whole pass-through lifecycle; a mutant of this wire-up never runs.
    #[cfg_attr(test, mutants::skip)]
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        let endpoint = create_pass_through_route(
            RouteFactoryDeps {
                handler: Arc::clone(&self.handler),
                parts: FactoryParts {
                    completion: Arc::clone(&self.completion),
                    adapters: Arc::clone(&self.adapters),
                    sse: Arc::clone(&self.sse),
                    ping_interval_seconds: self.ping_interval_seconds.clone(),
                },
            },
            params,
        );
        endpoint.call(call).await
    }
}

// the provider families' targets are URLs, which get_instance_fn never imports, so their routes skip the adapter lookup
#[async_trait]
impl PassThroughRoutes for UrlEndpoints {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        self.endpoint(params).call(call).await
    }
}
