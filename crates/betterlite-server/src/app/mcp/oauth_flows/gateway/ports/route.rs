use super::{Access, Arc, AuthFailure, ServerState, errors::missing};
use crate::auth::{
    auth_errors::FailureContext, auth_identity::AuthContext, failures::stage_failure_response,
};
use crate::virtual_key_auth::{
    PopulatedRequest, Preflight, authorize, parsed_body, preflight, request_route,
};
use axum::body::{Body, Bytes, to_bytes};
use axum::response::Response;
use betterlite_auth::auth_headers::credential::SECURITY_KEY_HEADERS;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_destination::parameters::populate_request_parameters as populate;
use betterlite_error::{openai::body::OpenaiErrorBody, proxy_exception::ProxyException};
use betterlite_server_mcp::mcp::oauth_routes::ports::{RequestParts, RouteAuth};
use betterlite_server_mcp::mcp::oauth_routes::wire::query_parameters;
use http::{HeaderValue, Request, header};
use serde::Deserialize;
use std::collections::BTreeMap;
#[derive(Deserialize)]
struct Envelope {
    error: OpenaiErrorBody,
}
// Denied.failure precedes the failure hook and deferred parse errors. Only the response is final.
pub(super) async fn rejection(response: Response) -> AuthFailure {
    let status_code = response.status().as_u16();
    if let Ok(bytes) = to_bytes(response.into_body(), ApiLimits::default().max_json_bytes).await
        && let Ok(Envelope { error }) = serde_json::from_slice(&bytes)
        && let (Some(message), Some(kind), Some(code)) = (error.message, error.kind, error.code)
    {
        let exception = ProxyException {
            message,
            error_type: kind,
            param: error.param,
            openai_code: Some(code),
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
        let mut original =
            (self.current)().map_or_else(Request::default, |facts| facts.request.clone());
        original.uri_mut().clone_from(&request.uri);
        *original.method_mut() = request.method.parse()?;
        original.headers_mut().clone_from(&request.headers);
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
async fn policy(
    state: &Arc<ServerState>,
    raw: Request<Bytes>,
    data: &RequestData,
) -> Result<Request<Body>, AuthFailure> {
    let (mut parts, bytes) = raw.into_parts();
    let route = request_route(&parts);
    let mut parsed = match parsed_body(state, &parts, &bytes).await {
        Ok(body) => body,
        Err(refused) => return Err(rejection(*refused.response).await),
    };
    if parsed.parse_failure.is_some() {
        parts.extensions.remove::<AuthContext>();
    } else if route == "/introspect" {
        let query = query_parameters(parts.uri.query());
        parsed.body = populate(&parsed.body, data, &query, &route);
        if parts.extensions.get::<UserAPIKeyAuth>().is_none() {
            parts.extensions.remove::<AuthContext>();
        }
    } else {
        parsed.body.clone_from(data);
        parts.extensions.remove::<AuthContext>();
    }
    parts.extensions.insert(Arc::clone(state));
    let populated = PopulatedRequest { route, parsed };
    // The shared authorizer skips preflight for an admitted caller. Query fields still need the check.
    if parts.extensions.get::<AuthContext>().is_some() {
        let check = Preflight {
            state,
            route: &populated.route,
            headers: &parts.headers,
            body: &populated.parsed.body,
            bytes: &bytes,
        };
        if let Err(failure) = preflight(check) {
            parts.extensions.insert(populated);
            let request = Request::from_parts(parts, Body::empty());
            let hook = FailureContext::of(&request, None);
            return Err(rejection(hook.respond(&failure, stage_failure_response).await).await);
        }
    }
    parts.extensions.insert(populated);
    Ok(Request::from_parts(parts, Body::from(bytes)))
}
impl RouteAuth for Access {
    async fn authenticate(
        &self,
        request: &RequestParts,
        api_key: &str,
        request_data: &RequestData,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let unavailable = || *missing("OAuth authentication unavailable");
        let owner = self.state.get().ok_or_else(unavailable)?;
        let state = owner.upgrade().ok_or_else(unavailable)?;
        let custom = &state.auth_headers.settings.custom_key_header_name;
        let result = self.request(request, api_key, custom.as_deref());
        let raw = result.map_err(|error| AuthFailure::Other {
            message: error.to_string(),
            param: None,
        })?;
        let input = policy(&state, raw, request_data).await?;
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
