use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_passthrough::passthrough_common_routes::ports::{
    KeyAuthPort, ProviderTargetUrl, QueryRouteParams, QueryRoutePort, RequestStreaming,
    TargetUrlError,
};
use betterlite_server_passthrough::passthrough_openai_routes::ports::{
    PassThroughRoutePort, RouteCall, RouteParams,
};
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::app::pass_through::ports::vertex::KeyAuthAdapter;
use crate::passthrough_route_factory::EndpointCall;
use crate::passthrough_route_helpers::body::read_failure;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::passthrough_route_helpers::streaming::request_is_streaming;
use crate::passthrough_route_helpers::target_url::{
    TargetUrlError as JoinError, provider_target_url,
};
use crate::passthrough_saas_routes::forward::{exception_response, route_params};
use crate::vertex_passthrough_routes::deps::VertexKeyAuth;

// create_pass_through_route over the server's one route factory; a raised ProxyException becomes its JSON answer
pub struct FactoryRoutes {
    pub routes: Arc<dyn PassThroughRoutes>,
}

impl FactoryRoutes {
    async fn relay(
        &self,
        route: RouteParams,
        query_params: Option<IndexMap<String, String>>,
        call: RouteCall<'_>,
    ) -> Response {
        let mut params = route_params(
            route.endpoint,
            route.target,
            route.custom_headers,
            route.custom_llm_provider.as_deref(),
            Some(route.is_streaming_request),
        );
        params.query_params = query_params;
        let endpoint_call = EndpointCall {
            request: call.request,
            response: call.response,
            auth: call.key,
            subpath: None,
        };
        match self.routes.call_route(params, endpoint_call).await {
            Ok(response) => response,
            Err(exception) => exception_response(&exception),
        }
    }
}

#[async_trait]
impl PassThroughRoutePort for FactoryRoutes {
    async fn call_route(&self, params: RouteParams, call: RouteCall<'_>) -> Response {
        self.relay(params, None, call).await
    }
}

#[async_trait]
impl QueryRoutePort for FactoryRoutes {
    async fn call_route(&self, params: QueryRouteParams, call: RouteCall<'_>) -> Response {
        self.relay(params.route, params.query_params, call).await
    }
}

// user_api_key_auth(request=request, api_key=...) for the Gemini route, answering the ProxyException it raises
#[async_trait]
impl KeyAuthPort for KeyAuthAdapter {
    async fn authenticate(
        &self,
        api_key: &SecretString,
        request: &mut Request,
    ) -> Result<UserAPIKeyAuth, Response> {
        VertexKeyAuth::authenticate(self, api_key, request)
            .await
            .map_err(|failure| exception_response(as_proxy_exception(&failure).exception()))
    }
}

// B3618's provider_target_url and request_is_streaming behind B3619's seams
pub struct RouteHelpers;

impl ProviderTargetUrl for RouteHelpers {
    fn target_url(&self, base: &str, endpoint: &str) -> Result<String, TargetUrlError> {
        provider_target_url(base, endpoint).map_err(|error| {
            tracing::warn!(%error, "the provider target URL could not be joined");
            match error {
                JoinError::InvalidBase { base: invalid, .. } => {
                    TargetUrlError::InvalidBase { base: invalid }
                }
                JoinError::InvalidEndpoint {
                    endpoint: invalid, ..
                } => TargetUrlError::InvalidEndpoint { endpoint: invalid },
            }
        })
    }
}

#[async_trait]
impl RequestStreaming for RouteHelpers {
    async fn is_streaming(&self, request: &mut Request) -> Result<bool, Response> {
        request_is_streaming(request)
            .await
            .map_err(|error| read_failure(&error))
    }
}
