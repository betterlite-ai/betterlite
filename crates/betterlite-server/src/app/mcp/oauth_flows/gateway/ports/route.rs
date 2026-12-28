use super::{Access, Arc, AuthFailure, ServerState, errors};
use crate::auth::{
    auth_errors::FailureContext, auth_identity::AuthContext, failures::stage_failure_response,
    route_match::decoded_route_path,
};
use crate::virtual_key_auth::{Preflight, RouteScope, authorize, intake::Source, preflight};
use axum::body::{Body, Bytes, to_bytes};
use axum::response::Response;
use betterlite_auth::auth_errors::request_state::BodySource as _;
use betterlite_auth::auth_headers::credential::SECURITY_KEY_HEADERS;
use betterlite_auth::auth_route_patterns::canonical;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_destination::parameters::populate_request_parameters as populate;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_mcp::mcp::oauth_routes::ports::{RequestParts, RouteAuth};
use betterlite_server_mcp::mcp::oauth_routes::wire::query_parameters;
use http::{HeaderValue, Request, header, request::Parts};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Envelope {
    error: Rejection,
}
#[derive(Deserialize)]
struct Rejection {
    message: String,
    r#type: String,
    param: Option<String>,
    code: String,
}

// Denied.failure precedes the failure hook and deferred parse errors. Only the response is final.
pub(super) async fn rejection(response: Response) -> AuthFailure {
    let status_code = response.status().as_u16();
    let limit = ApiLimits::default().max_json_bytes;
    let body = to_bytes(response.into_body(), limit).await;
    if let Ok(bytes) = body
        && let Ok(Envelope { error }) = serde_json::from_slice(&bytes)
    {
        let exception = ProxyException {
            message: error.message,
            error_type: error.r#type,
            param: error.param,
            openai_code: Some(error.code),
            code: status_code.to_string(),
            headers: BTreeMap::new(),
            provider_specific_fields: BTreeMap::new(),
        };
        return AuthFailure::Proxy {
            exception,
            invalid_virtual_key: false,
        };
    }
    AuthFailure::Http {
        detail: "OAuth authentication failed".to_owned(),
        param: None,
        status_code,
        invalid_virtual_key: false,
    }
}

impl Access {
    pub(super) fn request(
        &self,
        request: &RequestParts,
        api_key: &str,
        custom: Option<&str>,
    ) -> Result<Request<Bytes>, http::Error> {
        let mut original = if let Some(facts) = (self.current)() {
            facts.request.clone()
        } else {
            let mut raw = Request::new(Bytes::new());
            raw.uri_mut().clone_from(&request.uri);
            *raw.method_mut() = request.method.parse()?;
            raw.headers_mut().clone_from(&request.headers);
            raw
        };
        let headers = original.headers_mut();
        // Only the two browser dependencies can lend a cookie key. Registration passes a stripped key.
        let endpoint = request.uri.path().rsplit('/').next();
        if matches!(endpoint, Some("authorize" | "token")) {
            for name in SECURITY_KEY_HEADERS {
                if !custom.is_some_and(|configured| configured.eq_ignore_ascii_case(name)) {
                    headers.remove(name);
                }
            }
            let explicit = headers.get(header::AUTHORIZATION);
            let borrow = custom.is_none() && !api_key.is_empty();
            if borrow && explicit.is_none_or(HeaderValue::is_empty) {
                let mut bearer = HeaderValue::from_str(api_key)?;
                bearer.set_sensitive(true);
                headers.insert(header::AUTHORIZATION, bearer);
            }
        }
        Ok(original)
    }
}

fn policy_route(parts: &Parts) -> String {
    let path = parts.uri.path();
    let decoded = decoded_route_path(path);
    let mounted = parts.extensions.get::<RouteScope>();
    let scope = Ok(mounted.map(|root| canonical::ScopeFields {
        path: Some(&root.path),
        root_path: root.root_path.as_deref(),
        app_root_path: root.app_root_path.as_deref(),
    }));
    let url_path = decoded.as_deref().unwrap_or(path);
    canonical::get_request_route(&canonical::RequestRouteSource { scope, url_path })
}

async fn policy(
    raw: Request<Bytes>,
    state: &Arc<ServerState>,
    data: &RequestData,
) -> Result<Request<Body>, AuthFailure> {
    let (mut parts, bytes) = raw.into_parts();
    let route = policy_route(&parts);
    let mut source = Source {
        parts: &parts,
        bytes: &bytes,
        state,
    };
    let body = if route == "/introspect"
        && let Ok(fields) = source.read_body().await
    {
        let query = query_parameters(parts.uri.query());
        populate(&fields, data, &query, &route)
    } else {
        data.clone()
    };
    if route != "/introspect" || parts.extensions.get::<UserAPIKeyAuth>().is_none() {
        parts.extensions.remove::<AuthContext>();
    }
    parts.extensions.insert(Arc::clone(state));
    let check = preflight(Preflight {
        state,
        route: &route,
        headers: &parts.headers,
        body: &body,
        bytes: &bytes,
    });
    let input = Request::from_parts(parts, Body::from(bytes));
    if let Err(failure) = check {
        let json =
            serde_json::to_vec(&body).map_err(|error| *errors::missing(&error.to_string()))?;
        let context = FailureContext::of(&input, Some(&Bytes::from(json)));
        let response = context.respond(&failure, stage_failure_response).await;
        return Err(rejection(response).await);
    }
    Ok(input)
}

impl RouteAuth for Access {
    async fn authenticate(
        &self,
        request: &RequestParts,
        api_key: &str,
        request_data: &RequestData,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let unavailable = || *errors::missing("OAuth authentication unavailable");
        let owner = self.state.get().ok_or_else(unavailable)?;
        let state = owner.upgrade().ok_or_else(unavailable)?;
        let custom = &state.auth_headers.settings.custom_key_header_name;
        let result = self.request(request, api_key, custom.as_deref());
        let raw = result.map_err(|error| AuthFailure::Other {
            message: error.to_string(),
            param: None,
        })?;
        let input = policy(raw, &state, request_data).await?;
        let master = state.config.general_settings.master_key.clone();
        let check = authorize(state, master, input, stage_failure_response);
        let checked = match Box::pin(check).await {
            Ok(authenticated) => authenticated,
            Err(refused) => return Err(rejection(*refused.response).await),
        };
        let token = checked.extensions().get::<UserAPIKeyAuth>();
        token.cloned().ok_or_else(unavailable)
    }
}
