use super::Access;
use crate::auth::failures::stage_failure_response;
use crate::virtual_key_auth::{Denied, authorize};
use axum::body::{Body, to_bytes};
use betterlite_auth::{
    auth_backend_dispatch::errors, auth_errors::conversion::AuthFailure,
    auth_headers::credential::SECURITY_KEY_HEADERS, resolved_key::auth::UserAPIKeyAuth,
};
use betterlite_core::api::{api_boundaries::ApiLimits, request_destination::RequestData};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_mcp::mcp::oauth_routes::ports::{RequestParts, RouteAuth};
use http::{HeaderValue, Request, header};
use serde::Deserialize;
use std::sync::{Arc, Weak};

#[derive(Deserialize)]
struct Envelope {
    error: Rejection,
}
#[derive(Deserialize)]
struct Rejection {
    message: String,
    #[serde(rename = "type")]
    kind: String,
    param: Option<String>,
    code: String,
}

// Denied.failure precedes the failure hook and deferred parse errors. Only the response is final.
pub(super) async fn rejection(denied: Denied) -> AuthFailure {
    let status_code = denied.response.status().as_u16();
    let body = to_bytes(
        denied.response.into_body(),
        ApiLimits::default().max_json_bytes,
    )
    .await;
    if let Ok(bytes) = body
        && let Ok(envelope) = serde_json::from_slice::<Envelope>(&bytes)
    {
        let error = envelope.error;
        let exception = ProxyException::new(ProxyExceptionInit {
            message: error.message,
            error_type: error.kind,
            param: error.param,
            code: ExceptionCode::Text(error.code),
            ..ProxyExceptionInit::default()
        });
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
        body: Body,
        custom: Option<&str>,
    ) -> Result<Request<Body>, http::Error> {
        let mut original = if let Some(facts) = (self.current)() {
            if let Some(form) = &facts.form {
                return Ok(Request::from_parts(
                    facts.parts.clone(),
                    Body::from(form.clone()),
                ));
            }
            Request::from_parts(facts.parts.clone(), body)
        } else {
            let mut raw = Request::builder()
                .uri(&request.uri)
                .method(request.method.as_str())
                .body(body)?;
            raw.headers_mut().clone_from(&request.headers);
            raw
        };
        let headers = original.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        // Only the two browser dependencies can lend a cookie key. Registration passes a stripped key.
        let endpoint = request.uri.path().rsplit('/').next();
        if matches!(endpoint, Some("authorize" | "token")) {
            for name in SECURITY_KEY_HEADERS {
                if !custom.is_some_and(|configured| configured.eq_ignore_ascii_case(name)) {
                    headers.remove(name);
                }
            }
            let explicit = headers.get(header::AUTHORIZATION);
            if !api_key.is_empty() && explicit.is_none_or(HeaderValue::is_empty) {
                let mut bearer = HeaderValue::from_str(api_key)?;
                bearer.set_sensitive(true);
                headers.insert(header::AUTHORIZATION, bearer);
            }
        }
        Ok(original)
    }
}

impl RouteAuth for Access {
    async fn authenticate(
        &self,
        request: &RequestParts,
        api_key: &str,
        request_data: &RequestData,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let invalid = |message| AuthFailure::Other {
            message,
            param: None,
        };
        let unavailable = || *errors::missing("OAuth authentication unavailable");
        let state = self
            .state
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(unavailable)?;
        let body = serde_json::to_vec(request_data).map_err(|error| invalid(error.to_string()))?;
        let custom = &state.auth_headers.settings.custom_key_header_name;
        let mut original = self
            .request(request, api_key, Body::from(body), custom.as_deref())
            .map_err(|error| invalid(error.to_string()))?;
        original.extensions_mut().insert(Arc::clone(&state));
        let master = state.config.general_settings.master_key.clone();
        let check = authorize(state, master, original, stage_failure_response);
        let checked = match Box::pin(check).await {
            Ok(authenticated) => authenticated,
            Err(refused) => return Err(rejection(refused).await),
        };
        checked
            .extensions()
            .get::<UserAPIKeyAuth>()
            .cloned()
            .ok_or_else(unavailable)
    }
}
