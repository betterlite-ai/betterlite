use std::mem;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::Entry;
use axum::http::{HeaderName, HeaderValue, header};
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_headers::credential::SECURITY_KEY_HEADERS;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_passthrough::passthrough_common_routes::ports::{
    KeyAuthPort, ProviderTargetUrl, QueryRouteParams, QueryRoutePort, RequestStreaming,
    TargetUrlError,
};
use betterlite_server_passthrough::passthrough_openai_routes::ports::{
    PassThroughRoutePort, RouteCall, RouteParams,
};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use crate::app::pass_through::IntakeDone;
use crate::app::pass_through::ports::vertex::KeyAuthAdapter;
use crate::auth::failures::stage_failure_response;
use crate::passthrough_route_factory::EndpointCall;
use crate::passthrough_route_helpers::body::read_failure;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::passthrough_route_helpers::streaming::request_is_streaming;
use crate::passthrough_route_helpers::target_url::{
    TargetUrlError as JoinError, provider_target_url,
};
use crate::passthrough_saas_routes::forward::{exception_response, route_params};
use crate::state::ServerState;
use crate::virtual_key_auth::authorize;

// the api base can carry a credential, so neither the log nor the answer repeats it
const REDACTED_BASE: &str = "(redacted)";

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

// user_api_key_auth(request=request, api_key=...) for the Gemini route: its denial is the answer the key auth gives, and the intake ends when the check returns
#[async_trait]
impl KeyAuthPort for KeyAuthAdapter {
    async fn authenticate(
        &self,
        api_key: &SecretString,
        request: &mut Request,
    ) -> Result<UserAPIKeyAuth, Response> {
        let Ok(credential) = HeaderValue::from_str(api_key.expose_secret()) else {
            let unusable = AuthFailure::Http {
                detail: "the API key is not a valid header value".to_owned(),
                param: None,
                status_code: 401,
                invalid_virtual_key: false,
            };
            return Err(exception_response(
                as_proxy_exception(&unusable).exception(),
            ));
        };
        let (parts, body) = mem::take(request).into_parts();
        let keyed = keyed_copy(
            &self.state,
            Request::from_parts(parts.clone(), body),
            credential,
        );
        let master = self.state.config.general_settings.master_key.clone();
        let state = Arc::clone(&self.state);
        let checked = Box::pin(authorize(state, master, keyed, stage_failure_response)).await;
        if let Some(IntakeDone(done)) = parts.extensions.get::<IntakeDone>() {
            done.notify_one();
        }
        let (kept, identity) = match checked {
            Ok(authenticated) => {
                let token = authenticated.extensions().get::<UserAPIKeyAuth>().cloned();
                let missing = AuthFailure::Other {
                    message: "the key check returned no identity".to_owned(),
                    param: None,
                };
                let answer = token
                    .ok_or_else(|| exception_response(as_proxy_exception(&missing).exception()));
                (authenticated.into_body(), answer)
            }
            Err(denied) => (Body::empty(), Err(*denied.response)),
        };
        *request = Request::from_parts(parts, kept);
        identity
    }
}

// the key check reads a copy that carries the explicit key and the litellm_key_header_name header user_api_key_auth reads before it, so the route keeps its own headers
pub(super) fn keyed_copy(
    state: &Arc<ServerState>,
    mut keyed: Request,
    mut credential: HeaderValue,
) -> Request {
    let custom = state
        .auth_headers
        .settings
        .custom_key_header_name
        .as_deref();
    let headers = keyed.headers_mut();
    for name in SECURITY_KEY_HEADERS {
        if !custom.is_some_and(|kept| kept.eq_ignore_ascii_case(name)) {
            headers.remove(name);
        }
    }
    let configured = custom.and_then(|name| HeaderName::from_bytes(name.as_bytes()).ok());
    if let Some(name) = configured.as_ref()
        && let Entry::Occupied(mut kept) = headers.entry(name)
    {
        for value in &mut kept {
            value.set_sensitive(true);
        }
    }
    // get_api_key_from_custom_header reads the caller's own header in place of the explicit key, so a configured Authorization stays as sent, absent included
    if configured.as_ref() != Some(&header::AUTHORIZATION) {
        credential.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, credential);
    }
    let extensions = keyed.extensions_mut();
    extensions.remove::<AuthContext>();
    extensions.insert(Arc::clone(state));
    keyed
}

// B3618's provider_target_url and request_is_streaming behind B3619's seams
pub struct RouteHelpers;

impl ProviderTargetUrl for RouteHelpers {
    fn target_url(&self, base: &str, endpoint: &str) -> Result<String, TargetUrlError> {
        provider_target_url(base, endpoint).map_err(|error| match error {
            JoinError::InvalidBase { source, .. } => {
                tracing::warn!(%source, "the provider api base is not a valid URL");
                TargetUrlError::InvalidBase {
                    base: REDACTED_BASE.to_owned(),
                }
            }
            JoinError::InvalidEndpoint {
                endpoint: invalid,
                source,
            } => {
                tracing::warn!(%source, "the provider endpoint is not a valid URL");
                TargetUrlError::InvalidEndpoint { endpoint: invalid }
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
