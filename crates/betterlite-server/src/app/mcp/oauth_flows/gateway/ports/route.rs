use super::{Access, Arc, AuthFailure, ServerState, errors::missing};
use crate::auth::{
    auth_errors::FailureContext, auth_identity::AuthContext, auth_key_lookup::authenticator_for,
    failures::stage_failure_response, route_match::decoded_route_path,
};
use crate::virtual_key_auth::{Preflight, RouteScope, authorize, intake::Source, preflight};
use axum::body::{Body, Bytes, to_bytes};
use axum::response::Response;
use betterlite_auth::auth_errors::request_state::BodySource as _;
use betterlite_auth::auth_headers::credential::SECURITY_KEY_HEADERS;
use betterlite_auth::auth_route_patterns::canonical;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_destination::parameters::populate_request_parameters as populate;
use betterlite_core::api::{api_boundaries::ApiLimits, request_body::normalize_media_type};
use betterlite_error::{openai::body::OpenaiErrorBody, proxy_exception::ProxyException};
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::oauth_routes::ports::{RequestParts, RouteAuth};
use betterlite_server_mcp::mcp::oauth_routes::wire::{header_text, query_parameters};
use form_urlencoded::Serializer;
use http::{HeaderValue, Request, header, request::Parts};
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
fn credentials(check: Preflight<'_>, json: Bytes, raw: Option<Bytes>) -> serde_json::Result<Body> {
    if let Some(bytes) = raw {
        return Ok(Body::from(bytes));
    }
    let media = header_text(check.headers, "content-type").unwrap_or_default();
    if normalize_media_type(&media) != "application/x-www-form-urlencoded" {
        return Ok(Body::from(json));
    }
    let mut form = Serializer::new(String::new());
    for (name, value) in check.body {
        if let Json::Text(text) = value {
            form.append_pair(name, text);
        } else {
            form.append_pair(name, &serde_json::to_string(value)?);
        }
    }
    Ok(Body::from(form.finish()))
}
type Prepared = Result<(Request<Body>, Option<FailureContext>), AuthFailure>;
async fn policy(state: &Arc<ServerState>, raw: Request<Bytes>, data: &RequestData) -> Prepared {
    let (mut parts, bytes) = raw.into_parts();
    let route = policy_route(&parts);
    parts.extensions.insert(Arc::clone(state));
    if route != "/introspect" || parts.extensions.get::<UserAPIKeyAuth>().is_none() {
        parts.extensions.remove::<AuthContext>();
    }
    let mut source = Source {
        parts: &parts,
        bytes: &bytes,
        state,
    };
    let Ok(fields) = source.read_body().await else {
        parts.extensions.remove::<AuthContext>();
        return Ok((Request::from_parts(parts, Body::from(bytes)), None));
    };
    let body = (route == "/introspect")
        .then(|| populate(&fields, data, &query_parameters(parts.uri.query()), &route));
    let populated = body.as_ref().unwrap_or(data);
    let invalid = |error: serde_json::Error| *missing(&error.to_string());
    let json = Bytes::from(serde_json::to_vec(populated).map_err(invalid)?);
    let mut view = Request::from_parts(parts.clone(), Body::empty());
    *view.uri_mut() = route.parse().unwrap_or_else(|_| parts.uri.clone());
    let context = FailureContext::of(&view, Some(&json));
    let check = Preflight {
        state,
        route: &route,
        headers: &parts.headers,
        body: populated,
        bytes: &bytes,
    };
    if let Err(failure) = preflight(check) {
        return Err(rejection(context.respond(&failure, stage_failure_response).await).await);
    }
    let original = (&fields == populated).then(|| bytes.clone());
    let payload = credentials(check, json, original).map_err(invalid)?;
    let hook = prepare(&mut parts, bytes.len(), state).then_some(context);
    Ok((Request::from_parts(parts, payload), hook))
}
fn prepare(parts: &mut Parts, size: usize, state: &ServerState) -> bool {
    let headers = &mut parts.headers;
    let limit = state.auth_request_policy.settings.max_request_size_mb;
    let length = headers.get(header::CONTENT_LENGTH);
    if limit.is_some() && length.is_none_or(HeaderValue::is_empty) {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    }
    let endpoint = parts.uri.path().rsplit('/').next();
    if !matches!(endpoint, Some("authorize" | "token")) {
        return false;
    }
    if let Some(keys) = authenticator_for(&parts.extensions) {
        parts.extensions.insert(keys);
    }
    parts.extensions.remove::<Arc<ServerState>>();
    true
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
        let (input, context) = policy(&state, raw, request_data).await?;
        let master = state.config.general_settings.master_key.clone();
        let check = authorize(state, master, input, stage_failure_response);
        let checked = match Box::pin(check).await {
            Ok(authenticated) => authenticated,
            Err(refused) => {
                let response = if let (Some(hook), Some(failure)) = (context, refused.failure) {
                    hook.respond(&failure, stage_failure_response).await
                } else {
                    *refused.response
                };
                return Err(rejection(response).await);
            }
        };
        let token = checked.extensions().get::<UserAPIKeyAuth>();
        token.cloned().ok_or_else(unavailable)
    }
}
