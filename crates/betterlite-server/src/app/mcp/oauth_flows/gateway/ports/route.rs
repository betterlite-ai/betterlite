use super::{Access, Arc, AuthFailure, errors};
use crate::auth::{
    auth_errors::FailureContext, auth_identity::AuthContext, failures::stage_failure_response,
    request_body_safety::request_object,
};
use crate::virtual_key_auth::{Preflight, authorize, header_text, preflight};
use axum::body::{Body, Bytes, to_bytes};
use axum::response::Response;
use betterlite_auth::auth_headers::credential::SECURITY_KEY_HEADERS;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_destination::parameters::populate_request_parameters;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_mcp::mcp::oauth_routes::ports::{RequestParts, RouteAuth};
use betterlite_server_mcp::mcp::oauth_routes::wire::query_parameters;
use http::{HeaderValue, Request, header};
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

fn introspection_data(request: &Request<Bytes>) -> RequestData {
    let uri = request.uri();
    let media = header_text(request.headers(), "content-type").unwrap_or_default();
    let body = request_object(request.body(), &media).unwrap_or_default();
    let query = query_parameters(uri.query());
    populate_request_parameters(&body, &RequestData::new(), &query, uri.path())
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
        let mut raw = self
            .request(request, api_key, custom.as_deref())
            .map_err(|error| AuthFailure::Other {
                message: error.to_string(),
                param: None,
            })?;
        let route = request.uri.path();
        let data = (route == "/introspect").then(|| introspection_data(&raw));
        let body = data.as_ref().unwrap_or(request_data);
        if data.is_none() || raw.extensions().get::<UserAPIKeyAuth>().is_none() {
            raw.extensions_mut().remove::<AuthContext>();
        }
        raw.extensions_mut().insert(Arc::clone(&state));
        let policy = preflight(Preflight {
            state: &state,
            route,
            headers: raw.headers(),
            body,
            bytes: raw.body(),
        });
        let input = raw.map(Body::from);
        if let Err(failure) = policy {
            let json =
                serde_json::to_vec(body).map_err(|error| *errors::missing(&error.to_string()))?;
            let context = FailureContext::of(&input, Some(&Bytes::from(json)));
            let response = context.respond(&failure, stage_failure_response).await;
            return Err(rejection(response).await);
        }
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
