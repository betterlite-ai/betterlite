use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use axum::response::Response;

use crate::pass_through_credentials::{PassthroughEndpointRouter, VertexPassThroughCredentials};
use crate::passthrough_route_factory::EndpointCall;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::passthrough_saas_routes::forward::route_params;
use crate::vertex_passthrough_routes::deps::{
    RelayError, VertexCredentialLookup, VertexRelay, VertexRelayCall,
};

// the server's one credential router, which the config load and the model writes update in place
pub struct CredentialAdapter {
    pub router: Arc<RwLock<PassthroughEndpointRouter>>,
}

#[async_trait]
impl VertexCredentialLookup for CredentialAdapter {
    async fn credentials(
        &self,
        project: Option<&str>,
        location: Option<&str>,
    ) -> Option<VertexPassThroughCredentials> {
        self.router
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get_vertex_credentials(project, location)
    }
}

// the server's HandlerRoutes builds the endpoint over its one PassThroughHandler on every call
pub struct RelayAdapter {
    pub routes: Arc<dyn PassThroughRoutes>,
}

#[async_trait]
impl VertexRelay for RelayAdapter {
    async fn relay(&self, call: VertexRelayCall<'_>) -> Result<Response, RelayError> {
        let params = route_params(
            call.endpoint.to_owned(),
            call.target.to_owned(),
            call.custom_headers,
            None,
            Some(call.is_streaming),
        );
        let endpoint_call = EndpointCall {
            request: call.request,
            response: call.response,
            auth: call.auth,
            subpath: None,
        };
        self.routes
            .call_route(params, endpoint_call)
            .await
            .map_err(RelayError::Proxy)
    }
}
