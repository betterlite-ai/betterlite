use std::mem;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, header};
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_headers::credential::SECURITY_KEY_HEADERS;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use futures_util::FutureExt as _;
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth::auth_errors::raised_exception;
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::failures::stage_failure_response;
use crate::pass_through_credentials::{PassthroughEndpointRouter, VertexPassThroughCredentials};
use crate::passthrough_route_factory::EndpointCall;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::passthrough_saas_routes::forward::route_params;
use crate::state::ServerState;
use crate::vertex_passthrough_routes::deps::{
    RelayError, VertexCredentialLookup, VertexKeyAuth, VertexRelay, VertexRelayCall,
};
use crate::virtual_key_auth::{Denied, authorize};

// user_api_key_auth(request=request, api_key=...): the key check reads a copy that carries only the explicit key, so the route keeps its own headers
pub struct KeyAuthAdapter {
    pub state: Arc<ServerState>,
}

#[async_trait]
impl VertexKeyAuth for KeyAuthAdapter {
    async fn authenticate(
        &self,
        api_key: &SecretString,
        request: &mut Request,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let credential = HeaderValue::from_str(api_key.expose_secret()).map_err(|_invalid| {
            AuthFailure::Http {
                detail: "the API key is not a valid header value".to_owned(),
                param: None,
                status_code: 401,
                invalid_virtual_key: false,
            }
        })?;
        let (parts, body) = mem::take(request).into_parts();
        let mut keyed = Request::from_parts(parts.clone(), body);
        let headers = keyed.headers_mut();
        for name in SECURITY_KEY_HEADERS {
            headers.remove(name);
        }
        headers.insert(header::AUTHORIZATION, credential);
        keyed.extensions_mut().remove::<AuthContext>();
        keyed.extensions_mut().insert(Arc::clone(&self.state));
        let master = self.state.config.general_settings.master_key.clone();
        let state = Arc::clone(&self.state);
        let check = authorize(state, master, keyed, stage_failure_response);
        let authenticated = match check.boxed().await {
            Ok(authenticated) => authenticated,
            Err(denied) => {
                *request = Request::from_parts(parts, Body::empty());
                return Err(denial_failure(denied));
            }
        };
        let token = authenticated.extensions().get::<UserAPIKeyAuth>().cloned();
        *request = Request::from_parts(parts, authenticated.into_body());
        token.ok_or_else(|| AuthFailure::Other {
            message: "the key check returned no identity".to_owned(),
            param: None,
        })
    }
}

// the key validation's own failure passes through unchanged, and every other stage answers the HTTPException it raised
fn denial_failure(denied: Denied) -> AuthFailure {
    let unraised = AuthFailure::Http {
        detail: String::new(),
        param: None,
        status_code: denied.response.status().as_u16(),
        invalid_virtual_key: false,
    };
    let Some(failure) = denied.failure else {
        return unraised;
    };
    if let StageFailure::ResolvedKey(failed) = failure.as_ref() {
        return failed.source.as_ref().clone();
    }
    raised_exception(&failure).map_or(unraised, |exception| AuthFailure::Proxy {
        exception,
        invalid_virtual_key: false,
    })
}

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
